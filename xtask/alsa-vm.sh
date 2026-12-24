#!/usr/bin/env bash
# Runs a test binary in a small VM that has the ALSA sequencer, for machines whose own kernel
# has none (CI runners, WSL2). `cargo xtask verify --suite headless` uses it for MIDI-02 when
# RAWDAWG_ALSA_VM names a prepared folder. See docs/TESTING.md.
#
#   alsa-vm.sh prepare <folder>     fetch Ubuntu's stock kernel, its sound modules and busybox
#   alsa-vm.sh <binary> [args...]   run it in the VM (a Cargo runner); exits with its status
#
# Needs an x86-64 Ubuntu with qemu-system-x86, cpio and zstd. Installs nothing and needs no root;
# uses KVM where /dev/kvm can be opened, and is slower without it. The VM has no disk or network.
set -euo pipefail

# in the order they are loaded
modules=(soundcore snd snd-timer snd-seq-device snd-seq)

fail() { echo "alsa-vm: $*" >&2; exit 1; }

prepare() {
  local vm="$1" work image kernel m f
  mkdir -p "$vm/modules"
  vm="$(cd "$vm" && pwd)"
  work="$(mktemp -d)"
  trap "rm -rf -- '$work'" EXIT
  image="$(apt-cache depends linux-image-generic | sed -n 's/^ *Depends: \(linux-image-[0-9][^ ]*\)$/\1/p' | head -n 1)"
  [ -n "$image" ] || fail "apt knows no linux-image-generic kernel (run apt-get update)"
  kernel="${image#linux-image-}"
  # (apt checks the packages against the archive's signature; they are unpacked, not installed)
  (cd "$work" && apt-get download "$image" "linux-modules-$kernel" busybox-static)
  for f in "$work"/*.deb; do dpkg-deb -x "$f" "$work/files"; done
  cp "$work/files/boot/vmlinuz-$kernel" "$vm/vmlinuz"
  cp "$(find "$work/files" -type f -name busybox | head -n 1)" "$vm/busybox"
  for m in "${modules[@]}"; do
    f="$(find "$work/files" -type f \( -name "$m.ko" -o -name "$m.ko.zst" \) | head -n 1)"
    [ -n "$f" ] || fail "linux-modules-$kernel has no module $m"
    case "$f" in
      *.zst) zstd -dqf "$f" -o "$vm/modules/$m.ko" ;;
      *) cp "$f" "$vm/modules/$m.ko" ;;
    esac
  done
  echo "alsa-vm: kernel $kernel is ready in $vm"
}

run() {
  local vm="${RAWDAWG_ALSA_VM:?names no folder made by: alsa-vm.sh prepare <folder>}" work root lib status
  [ -f "$vm/vmlinuz" ] || fail "$vm has no kernel; make it with: alsa-vm.sh prepare $vm"
  work="$(mktemp -d)"
  trap "rm -rf -- '$work'" EXIT
  root="$work/root"
  mkdir -p "$root"/{bin,proc,sys,dev,tmp,modules,usr/share}
  cp "$vm/busybox" "$root/bin/busybox"
  cp "$vm"/modules/*.ko "$root/modules/"
  cp -r /usr/share/alsa "$root/usr/share/"
  cp "$1" "$root/bin/under-test"
  shift
  if [ $# -gt 0 ]; then printf '%s\n' "$@"; fi > "$root/args"
  # the libraries it is linked with, from this machine
  ldd "$root/bin/under-test" | grep -oE '/[^ ]+' | sort -u | while read -r lib; do
    mkdir -p "$root$(dirname "$lib")"
    cp -L "$lib" "$root$lib"
  done
  {
    cat <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/bin HOME=/tmp RUST_BACKTRACE=1
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t tmpfs tmp /tmp
INIT
    printf 'insmod /modules/%s.ko\n' "${modules[@]}"
    cat <<'INIT'
set --
while IFS= read -r arg; do set -- "$@" "$arg"; done < /args
echo # (the firmware leaves an unfinished line)
echo "alsa-vm: Linux $(uname -r)"
if [ -c /dev/snd/seq ]; then
  under-test "$@" > /tmp/output 2>&1
  status=$?
  cat /tmp/output
else
  echo "alsa-vm: no /dev/snd/seq in the VM"
  status=1
fi
echo "alsa-vm: exit status $status"
poweroff -f
INIT
  } > "$root/init"
  chmod +x "$root/init"
  (cd "$root" && find . | cpio -o -H newc --quiet -R 0:0 | gzip -1) > "$work/initrd"
  # (loglevel=1: no kernel message but a panic gets in between the output)
  timeout 300 qemu-system-x86_64 -accel kvm -accel tcg -cpu max -smp 2 -m 1024 \
    -display none -monitor none -serial stdio -nic none -no-reboot \
    -kernel "$vm/vmlinuz" -initrd "$work/initrd" -append "console=ttyS0 loglevel=1 panic=-1" \
    < /dev/null > "$work/console" || echo "alsa-vm: qemu ended with status $?" >&2
  tr -d '\r' < "$work/console" | sed -n '/^alsa-vm: Linux/,$p'
  status="$(tr -d '\r' < "$work/console" | sed -n 's/^alsa-vm: exit status \([0-9]*\)$/\1/p' | tail -n 1)"
  if [ -z "$status" ]; then
    tail -n 20 "$work/console" >&2
    fail "the VM ended without a result"
  fi
  return "$status"
}

case "${1:-}" in
  prepare) [ $# -eq 2 ] || fail "usage: alsa-vm.sh prepare <folder>"; prepare "$2" ;;
  "") fail "usage: alsa-vm.sh prepare <folder> | alsa-vm.sh <binary> [args...]" ;;
  *) run "$@" ;;
esac
