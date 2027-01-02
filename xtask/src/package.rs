//! Native packaging (PLAT-04, ROADMAP M8): Ubuntu `.deb`, Windows MSI (WiX) and a
//! portable Windows directory/zip. No AppImage, Snap or Flatpak.
//!
//! Every package carries the `rawdawg` binary, the CLAP module and the VST3 bundle,
//! the user guide, the license, a third-party license report and a CycloneDX SBOM
//! generated from `cargo metadata`; `SHA256SUMS` covers the produced artifacts.
//! Legal publisher identity, signing and name clearance remain owner decisions: the
//! packages name the display brand only and are unsigned.

use anyhow::{Context, bail};
use rawdawg_ui::app_icon;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DISPLAY_NAME: &str = "rawDAWg";
pub const TAGLINE: &str = "Less thinking. More noise.";
pub const PACKAGE: &str = "rawdawg";
pub const HOMEPAGE: &str = "https://github.com/rawdawg-audio/rawDAWg";
/// Maintainer field: the display brand until the owner records a legal publisher identity.
pub const MAINTAINER: &str = "rawDAWg <noreply@rawdawg.invalid>";
pub const MIME_PROJECT: &str = "application/x-rawdawg-project";
pub const MIME_PRESET: &str = "application/x-rawdawg-preset";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Deb,
    Msi,
    Portable,
}

/// What a package run produced.
#[derive(Debug, Default)]
pub struct Produced {
    pub artifacts: Vec<PathBuf>,
    pub staging: PathBuf,
    pub warnings: Vec<String>,
}

fn run(cmd: &mut Command) -> anyhow::Result<()> {
    let status = cmd.status().with_context(|| format!("running {cmd:?}"))?;
    if !status.success() {
        bail!("{cmd:?} failed with {status}");
    }
    Ok(())
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in [bin.to_owned(), format!("{bin}.exe")] {
            let p = dir.join(&name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// The Debian package version: a semver pre-release (`0.2.0-rc.1`) becomes `0.2.0~rc.1`, which
/// Debian orders before `0.2.0` (a plain hyphen would be read as a Debian revision).
pub fn deb_version() -> String {
    version().replacen('-', "~", 1)
}

/// The MSI product version: Windows Installer accepts only numeric `major.minor.build`, so a
/// pre-release suffix is dropped (file names keep the full version).
pub fn msi_version() -> &'static str {
    version().split(['-', '+']).next().unwrap_or("0.0.0")
}

pub fn version() -> &'static str {
    rawdawg_types::VERSION
}

/// Release build of the whole workspace (binary + plugin modules), locked.
pub fn build_release(root: &Path) -> anyhow::Result<PathBuf> {
    run(Command::new("cargo").current_dir(root).args(["build", "--workspace", "--release", "--locked"]))?;
    Ok(root.join("target").join("release"))
}

// ---------------------------------------------------------------------------------------------
// shared payload: icon, licenses, SBOM

/// `cargo xtask icon --source <png>`: write `assets/icons/favicon.ico`, the one committed icon
/// every window and package uses (ADR 0014), from the owner's master image.
pub fn make_icon(root: &Path, source: &Path) -> anyhow::Result<PathBuf> {
    let master = image::open(source).with_context(|| format!("reading {}", source.display()))?.into_rgba8();
    let ico = ico_from_master(&master)?;
    let path = root.join("assets").join("icons").join("favicon.ico");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, &ico).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The ICO for a square master at least as large as the largest icon size. A larger master is
/// first reduced to the largest size, and every smaller entry is reduced (Lanczos3) from that
/// largest entry's pixels, so the committed file can always be remade from its own largest
/// entry: that entry is the canonical master. A master of exactly the largest size is used as it
/// is; nothing is ever upscaled. Only pixels are encoded, so the master's metadata (EXIF, ICC,
/// XMP) is not carried over. The same master gives the same bytes.
pub fn ico_from_master(master: &image::RgbaImage) -> anyhow::Result<Vec<u8>> {
    let (w, h) = master.dimensions();
    let largest = app_icon::SIZES[app_icon::SIZES.len() - 1];
    if w != h {
        bail!("the icon master is {w}×{h}; it must be square");
    }
    if w < largest {
        bail!("the icon master is {w}×{h}; it must be at least {largest}×{largest} (icons are never upscaled)");
    }
    let reduce = |img: &image::RgbaImage, size: u32| image::imageops::resize(img, size, size, image::imageops::FilterType::Lanczos3);
    let canonical = if w == largest { master.clone() } else { reduce(master, largest) };
    let mut pngs = Vec::new();
    for size in app_icon::SIZES {
        pngs.push(encode_png(&if size == largest { canonical.clone() } else { reduce(&canonical, size) })?);
    }
    Ok(ico_bytes(&app_icon::SIZES, &pngs))
}

fn encode_png(img: &image::RgbaImage) -> anyhow::Result<Vec<u8>> {
    use image::ImageEncoder as _;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive).write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)?;
    Ok(out)
}

/// A Windows `.ico` holding PNG-compressed images (supported since Windows Vista).
fn ico_bytes(sizes: &[u32], pngs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (s, png) in sizes.iter().zip(pngs) {
        let dim = if *s >= 256 { 0u8 } else { *s as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes()); // colour planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for png in pngs {
        out.extend_from_slice(png);
    }
    out
}

/// The committed icon's entries, each decoded in full and checked against its directory size:
/// the package boundary, where an image that would not display must stop the build.
pub fn validated_icon() -> anyhow::Result<Vec<app_icon::IcoEntry<'static>>> {
    let entries = app_icon::entries(app_icon::ICO).map_err(|e| anyhow::anyhow!("assets/icons/favicon.ico: {e}"))?;
    for e in &entries {
        let img =
            image::load_from_memory_with_format(e.png, image::ImageFormat::Png).with_context(|| format!("assets/icons/favicon.ico: the {} px entry does not decode", e.size))?;
        if img.width() != e.size || img.height() != e.size {
            bail!("assets/icons/favicon.ico: the {} px entry decodes to {}×{}", e.size, img.width(), img.height());
        }
    }
    Ok(entries)
}

/// The committed icon's `size` px entry, as it is, once every entry decodes.
pub fn icon_png(size: u32) -> anyhow::Result<&'static [u8]> {
    validated_icon()?.into_iter().find(|e| e.size == size).map(|e| e.png).ok_or_else(|| anyhow::anyhow!("assets/icons/favicon.ico has no {size} px entry"))
}

fn write_icon_png(path: &Path, size: u32) -> anyhow::Result<()> {
    let png = icon_png(size)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, png).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn resource_kind(kind: u16) -> String {
    match kind {
        RT_ICON => "icon image".into(),
        RT_GROUP_ICON => "icon group".into(),
        other => format!("resource type {other}"),
    }
}

/// The icon an executable shows, as Windows loads it: icon group
/// [`app_icon::RESOURCE_ID`] (`RT_GROUP_ICON`) in the PE resource table and the `RT_ICON` images
/// it lists, as (size, image bytes) in the group's order.
pub fn exe_icon(exe: &[u8]) -> anyhow::Result<Vec<(u32, &[u8])>> {
    use object::LittleEndian as LE;
    use object::read::pe::{PeFile64, ResourceDirectoryEntryData, ResourceDirectoryTable, ResourceNameOrId};
    let file = PeFile64::parse(exe).map_err(|e| anyhow::anyhow!("not a 64-bit Windows executable: {e}"))?;
    let sections = file.section_table();
    let rsrc = file.data_directories().resource_directory(exe, &sections)?.ok_or_else(|| anyhow::anyhow!("it has no resource table"))?;
    let find = |table: &ResourceDirectoryTable<'_>, id: u16| -> anyhow::Result<Option<ResourceDirectoryEntryData<'_>>> {
        match table.entries.iter().find(|e| matches!(e.name_or_id(), ResourceNameOrId::Id(i) if i == id)) {
            Some(e) => Ok(Some(e.data(rsrc)?)),
            None => Ok(None),
        }
    };
    // type → id → language → data; any language will do (rc.exe writes one)
    let resource = |kind: u16, id: u16| -> anyhow::Result<Option<&[u8]>> {
        let root = rsrc.root()?;
        let Some(ResourceDirectoryEntryData::Table(of_kind)) = find(&root, kind)? else { return Ok(None) };
        let Some(ResourceDirectoryEntryData::Table(langs)) = find(&of_kind, id)? else { return Ok(None) };
        // Windows picks among language versions by the user's UI languages: one version only,
        // so every user sees the image checked here
        let [only] = langs.entries else {
            let versions: Vec<String> = langs.entries.iter().map(|e| format!("{:#06x}", e.name_or_id.get(LE) & 0xFFFF)).collect();
            bail!("{} {id} has {} language versions [{}]; Windows picks one by the user's language, so it must have one", resource_kind(kind), versions.len(), versions.join(", "));
        };
        let ResourceDirectoryEntryData::Data(entry) = only.data(rsrc)? else { bail!("{} {id} nests too deep", resource_kind(kind)) };
        let (rva, len) = (entry.offset_to_data.get(LE), entry.size.get(LE) as usize);
        let data = sections.pe_data_at(exe, rva).and_then(|d| d.get(..len)).ok_or_else(|| anyhow::anyhow!("{} {id} lies outside the file", resource_kind(kind)))?;
        Ok(Some(data))
    };
    // Explorer shows the first icon group, and named groups sort before numbered ones: the exe
    // holds one group, numbered RESOURCE_ID, so the group checked here is the one shown
    let root = rsrc.root()?;
    let groups = match find(&root, RT_GROUP_ICON)? {
        Some(ResourceDirectoryEntryData::Table(t)) => t.entries.iter().map(|e| e.name_or_id()).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    match groups.as_slice() {
        [] => bail!("it has no icon group {}", app_icon::RESOURCE_ID),
        [ResourceNameOrId::Id(id)] if *id == app_icon::RESOURCE_ID => {}
        _ => {
            let names: Vec<String> = groups
                .iter()
                .map(|g| match g {
                    ResourceNameOrId::Id(id) => id.to_string(),
                    ResourceNameOrId::Name(n) => format!("{:?}", n.to_string_lossy(rsrc).unwrap_or_default()),
                })
                .collect();
            bail!("it has the icon groups [{}]; Explorer shows the first, so it must hold group {} alone", names.join(", "), app_icon::RESOURCE_ID);
        }
    }
    let group = resource(RT_GROUP_ICON, app_icon::RESOURCE_ID)?.ok_or_else(|| anyhow::anyhow!("it has no icon group {}", app_icon::RESOURCE_ID))?;
    // GRPICONDIR: reserved, type 1, count; then 14-byte GRPICONDIRENTRY records
    if group.len() < 6 || group[..4] != [0, 0, 1, 0] {
        bail!("icon group {} is malformed", app_icon::RESOURCE_ID);
    }
    let count = usize::from(u16::from_le_bytes([group[4], group[5]]));
    let records = group.get(6..6 + 14 * count).ok_or_else(|| anyhow::anyhow!("icon group {} is truncated", app_icon::RESOURCE_ID))?;
    let mut out = Vec::with_capacity(count);
    for r in records.as_chunks::<14>().0 {
        let size = if r[0] == 0 { 256 } else { u32::from(r[0]) };
        let bytes = u32::from_le_bytes([r[8], r[9], r[10], r[11]]) as usize;
        let id = u16::from_le_bytes([r[12], r[13]]);
        let image = resource(RT_ICON, id)?.ok_or_else(|| anyhow::anyhow!("icon group {} lists image {id}, which is missing", app_icon::RESOURCE_ID))?;
        if image.len() != bytes {
            bail!("icon image {id} is {} bytes, its group says {bytes}", image.len());
        }
        out.push((size, image));
    }
    Ok(out)
}

/// A Windows package's `rawdawg.exe` must show the rawDAWg icon in Explorer and shortcuts:
/// its icon group must list exactly the committed icon's entries, byte for byte. The icon the
/// app embeds for its own window does not count, only the resource Windows loads
/// (`crates/app/build.rs`).
pub fn require_icon(exe: &Path) -> anyhow::Result<()> {
    let bytes = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    check_exe_icon(&bytes)
        .with_context(|| format!("{} does not carry the rawDAWg icon resource. crates/app/build.rs compiles it with rc.exe from the Windows SDK (CONTRIBUTING.md)", exe.display()))
}

fn check_exe_icon(exe: &[u8]) -> anyhow::Result<()> {
    let found = exe_icon(exe)?;
    let expected = validated_icon()?;
    let sizes = |v: &mut dyn Iterator<Item = u32>| v.map(|s| s.to_string()).collect::<Vec<_>>().join(", ");
    if found.len() != expected.len() || found.iter().zip(&expected).any(|((s, img), e)| *s != e.size || *img != e.png) {
        bail!("its icon group holds [{}] px, not the committed icon's [{}] px byte for byte", sizes(&mut found.iter().map(|f| f.0)), sizes(&mut expected.iter().map(|e| e.size)));
    }
    Ok(())
}

/// A Windows package's `rawdawg.exe` must be a GUI program: Windows opens a terminal beside the
/// window of a console one (ADR 0026).
pub fn require_gui_program(exe: &Path) -> anyhow::Result<()> {
    let bytes = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let file = object::read::pe::PeFile64::parse(&*bytes).map_err(|e| anyhow::anyhow!("{} is not a 64-bit Windows executable: {e}", exe.display()))?;
    let subsystem = file.nt_headers().optional_header.subsystem.get(object::LittleEndian);
    if subsystem != object::pe::IMAGE_SUBSYSTEM_WINDOWS_GUI {
        bail!("{} is not a Windows GUI program (subsystem {subsystem}): a terminal would open beside its window. crates/app/src/main.rs sets `windows_subsystem`.", exe.display());
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct Metadata {
    packages: Vec<MetaPackage>,
}

#[derive(serde::Deserialize, Clone)]
struct MetaPackage {
    name: String,
    version: String,
    license: Option<String>,
    repository: Option<String>,
    source: Option<String>,
    description: Option<String>,
}

fn external_packages(root: &Path) -> anyhow::Result<Vec<MetaPackage>> {
    let out = Command::new("cargo").current_dir(root).args(["metadata", "--format-version", "1", "--locked"]).output().context("cargo metadata")?;
    if !out.status.success() {
        bail!("cargo metadata failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let meta: Metadata = serde_json::from_slice(&out.stdout)?;
    let mut pk: Vec<MetaPackage> = meta.packages.into_iter().filter(|p| p.source.is_some()).collect();
    pk.sort_by(|a, b| a.name.cmp(&b.name).then(a.version.cmp(&b.version)));
    Ok(pk)
}

/// The Steinberg ASIO SDK built into the Windows binary (through the `asio-sys` crate). It is
/// not a crate, so it is recorded here: version, the licence option rawDAWg uses, and the
/// trademark notice Steinberg's usage guidelines ask for (ADR 0010).
pub const ASIO_SDK_VERSION: &str = "2.3.4 (2025-10-15)";

pub fn asio_notice() -> String {
    format!(
        "Windows builds only: Steinberg ASIO SDK {ASIO_SDK_VERSION}, host interface, statically linked.\n\
         Used under the GNU General Public License version 3 (the SDK is dual-licensed: Steinberg ASIO\n\
         License or GPLv3), which is compatible with {DISPLAY_NAME}'s AGPL-3.0 license. The SDK sources are\n\
         published by Steinberg at https://www.steinberg.net/developers/ ; {DISPLAY_NAME}'s own sources are at\n\
         {HOMEPAGE} .\n\
         ASIO is a trademark and software of Steinberg Media Technologies GmbH.\n"
    )
}

/// `THIRD-PARTY-LICENSES.txt`: every external crate with its declared license expression.
pub fn third_party_report(root: &Path) -> anyhow::Result<String> {
    let pk = external_packages(root)?;
    let mut s = format!(
        "{DISPLAY_NAME} {} — third-party components (from Cargo.lock)\n\nDeclared license expressions as published by each crate; the full license texts ship with the crates' sources.\n\n",
        version()
    );
    for p in &pk {
        s.push_str(&format!("{} {}  {}  {}\n", p.name, p.version, p.license.as_deref().unwrap_or("UNKNOWN"), p.repository.as_deref().unwrap_or("")));
    }
    s.push_str("\nComponents that are not crates\n\n");
    s.push_str(&asio_notice());
    Ok(s)
}

/// Minimal CycloneDX 1.5 JSON SBOM of the dependency set.
pub fn sbom_json(root: &Path) -> anyhow::Result<String> {
    let pk = external_packages(root)?;
    let components: Vec<serde_json::Value> = pk
        .iter()
        .map(|p| {
            serde_json::json!({
                "type": "library",
                "name": p.name,
                "version": p.version,
                "purl": format!("pkg:cargo/{}@{}", p.name, p.version),
                "description": p.description.clone().unwrap_or_default(),
                "licenses": [{ "expression": p.license.clone().unwrap_or_else(|| "UNKNOWN".into()) }],
            })
        })
        .collect();
    let doc = serde_json::json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": { "component": { "type": "application", "name": PACKAGE, "version": version() } },
        "components": components,
    });
    Ok(serde_json::to_string_pretty(&doc)?)
}

/// Files shared by every package: docs, licenses, SBOM.
fn write_common_docs(root: &Path, docs: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(docs)?;
    std::fs::copy(root.join("LICENSE"), docs.join("LICENSE"))?;
    std::fs::copy(root.join("docs/USER_GUIDE.md"), docs.join("USER_GUIDE.md"))?;
    std::fs::copy(root.join("README.md"), docs.join("README.md"))?;
    std::fs::write(docs.join("THIRD-PARTY-LICENSES.txt"), third_party_report(root)?)?;
    std::fs::write(docs.join("sbom.cdx.json"), sbom_json(root)?)?;
    Ok(())
}

/// Lay out the VST3 bundle and the CLAP module from the release build into `plugins`.
fn write_plugin_bundles(release: &Path, clap_dir: &Path, vst3_dir: &Path) -> anyhow::Result<()> {
    let (clap_name, vst3_name) = if cfg!(target_os = "windows") { ("rawdawg_clap.dll", "rawdawg_vst3.dll") } else { ("librawdawg_clap.so", "librawdawg_vst3.so") };
    let clap = release.join(clap_name);
    let vst3 = release.join(vst3_name);
    if !clap.is_file() || !vst3.is_file() {
        bail!("plugin modules missing in {} (run cargo build --workspace --release)", release.display());
    }
    std::fs::create_dir_all(clap_dir)?;
    std::fs::copy(&clap, clap_dir.join("rawDAWg.clap"))?;
    let arch = if cfg!(target_os = "windows") { "x86_64-win" } else { "x86_64-linux" };
    let bundle = vst3_dir.join("rawDAWg.vst3").join("Contents");
    std::fs::create_dir_all(bundle.join(arch))?;
    std::fs::create_dir_all(bundle.join("Resources"))?;
    std::fs::copy(&vst3, bundle.join(arch).join(if cfg!(target_os = "windows") { "rawDAWg.vst3" } else { "rawDAWg.so" }))?;
    std::fs::write(bundle.join("Resources").join("moduleinfo.json"), moduleinfo_json()?)?;
    Ok(())
}

/// `moduleinfo.json` for the VST3 bundle (class list from the shared catalogue).
pub fn moduleinfo_json() -> anyhow::Result<String> {
    let plugins = rawdawg_plugin_api::exported_plugins();
    let classes: Vec<serde_json::Value> = plugins
        .iter()
        .map(|p| {
            let (pc, _) = rawdawg_vst3::class_ids(p);
            serde_json::json!({
                "CID": pc.iter().map(|b| format!("{:02X}", *b as u8)).collect::<String>(),
                "Category": "Audio Module Class",
                "Name": p.name,
                "Vendor": DISPLAY_NAME,
                "Version": version(),
                "SDKVersion": rawdawg_vst3::SDK_VERSION,
                "Sub Categories": p.vst3_subcategories().split('|').collect::<Vec<_>>(),
                "Class Flags": 0,
                "Cardinality": 2147483647
            })
        })
        .collect();
    let doc = serde_json::json!({
        "Name": DISPLAY_NAME,
        "Version": version(),
        "Factory Info": { "Vendor": DISPLAY_NAME, "URL": HOMEPAGE, "E-Mail": "", "Flags": { "Unicode": true, "Classes Discardable": false, "Component Non Discardable": false } },
        "Compatibility": [],
        "Classes": classes
    });
    Ok(serde_json::to_string_pretty(&doc)?)
}

pub fn desktop_entry() -> String {
    // Projects associate through the `project.rawdawg` marker each saved project carries.
    format!(
        "[Desktop Entry]\nType=Application\nName={DISPLAY_NAME}\nGenericName=Digital Audio Workstation\nComment={TAGLINE}\nExec={PACKAGE} --open %f\nTryExec={PACKAGE}\nIcon={PACKAGE}\nTerminal=false\nCategories=AudioVideo;Audio;Music;\nMimeType={MIME_PROJECT};{MIME_PRESET};\nKeywords=DAW;synth;music;audio;\nStartupWMClass={PACKAGE}\n"
    )
}

pub fn mime_xml() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mime-info xmlns="http://www.freedesktop.org/standards/shared-mime-info">
  <mime-type type="{MIME_PROJECT}">
    <comment>{DISPLAY_NAME} project</comment>
    <glob pattern="project.rawdawg" weight="80"/>
    <glob pattern="*.rawdawg"/>
  </mime-type>
  <mime-type type="{MIME_PRESET}">
    <comment>{DISPLAY_NAME} preset</comment>
    <sub-class-of type="application/zip"/>
    <glob pattern="*.rawdawgpreset"/>
  </mime-type>
</mime-info>
"#
    )
}

/// Debian control file.
pub fn deb_control(installed_kib: u64) -> String {
    format!(
        "Package: {PACKAGE}\nVersion: {ver}\nSection: sound\nPriority: optional\nArchitecture: amd64\nMaintainer: {MAINTAINER}\nInstalled-Size: {installed_kib}\nDepends: libc6 (>= 2.34), libgcc-s1, libasound2t64 (>= 1.2) | libasound2 (>= 1.2)\nRecommends: pipewire-alsa | pulseaudio\nSuggests: jackd2\nHomepage: {HOMEPAGE}\nDescription: native experimental digital audio workstation\n {DISPLAY_NAME}: {TAGLINE}\n A native Rust digital audio workstation with its own synthesizer and\n effect suite, CLAP/VST3 hosting and CLAP/VST3 exports of its\n instruments and effects. Offline, dark only.\n",
        ver = deb_version()
    )
}

fn dir_size(path: &Path) -> anyhow::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let p = entry?.path();
        total += if p.is_dir() { dir_size(&p)? } else { p.metadata()?.len() };
    }
    Ok(total)
}

/// Add or replace the entries for `files` in `dir/SHA256SUMS`, keeping the other packages'
/// entries (the MSI and the portable zip are built by separate commands into one folder).
fn checksums(dir: &Path, files: &[PathBuf]) -> anyhow::Result<PathBuf> {
    use std::io::Read;
    let path = dir.join("SHA256SUMS");
    let names: Vec<String> = files.iter().map(|f| f.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect();
    let mut text: String = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_once("  ").is_some_and(|(_, name)| !names.iter().any(|n| n == name) && dir.join(name).is_file()))
        .map(|l| format!("{l}\n"))
        .collect();
    for f in files {
        let mut h = Sha256::new();
        let mut file = std::fs::File::open(f)?;
        let mut buf = [0u8; 65536];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        text.push_str(&format!("{}  {}\n", h.hex(), f.file_name().unwrap().to_string_lossy()));
    }
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Build the Ubuntu `.deb` with `dpkg-deb` (no cargo-deb dependency). Returns the artifacts.
pub fn package_deb(root: &Path) -> anyhow::Result<Produced> {
    if !cfg!(target_os = "linux") {
        bail!("deb packaging runs on Ubuntu only");
    }
    let dpkg = which("dpkg-deb").ok_or_else(|| anyhow::anyhow!("dpkg-deb not found (install dpkg)"))?;
    let release = build_release(root)?;
    let out_dir = root.join("target").join("package");
    let name = format!("{PACKAGE}-{}-x86_64", version());
    let staging = out_dir.join(&name);
    let _ = std::fs::remove_dir_all(&staging);
    let usr = staging.join("usr");
    std::fs::create_dir_all(usr.join("bin"))?;
    std::fs::copy(release.join(PACKAGE), usr.join("bin").join(PACKAGE))?;
    write_plugin_bundles(&release, &usr.join("lib").join("clap"), &usr.join("lib").join("vst3"))?;
    let apps = usr.join("share").join("applications");
    std::fs::create_dir_all(&apps)?;
    std::fs::write(apps.join(format!("{PACKAGE}.desktop")), desktop_entry())?;
    let mime = usr.join("share").join("mime").join("packages");
    std::fs::create_dir_all(&mime)?;
    std::fs::write(mime.join(format!("{PACKAGE}.xml")), mime_xml())?;
    for size in app_icon::SIZES {
        write_icon_png(&usr.join("share").join("icons").join("hicolor").join(format!("{size}x{size}")).join("apps").join(format!("{PACKAGE}.png")), size)?;
    }
    let docs = usr.join("share").join("doc").join(PACKAGE);
    write_common_docs(root, &docs)?;
    // Debian keeps the license text in `copyright` (AGPL-3 is not in /usr/share/common-licenses)
    std::fs::remove_file(docs.join("LICENSE"))?;
    std::fs::write(docs.join("copyright"), deb_copyright(root)?)?;
    gzip_to(&deb_changelog(root), &docs.join("changelog.gz"))?;
    let man = usr.join("share").join("man").join("man1");
    std::fs::create_dir_all(&man)?;
    gzip_to(&man_page(&release.join(PACKAGE))?, &man.join(format!("{PACKAGE}.1.gz")))?;
    // the pinned fixtures double as demo projects (empty working folders are recreated on save)
    let demos = usr.join("share").join(PACKAGE).join("demos");
    copy_tree(&root.join("fixtures").join("demo-song.rawdawg"), &demos.join("demo-song.rawdawg"))?;
    remove_empty_dirs(&demos)?;
    let elf = vec![
        usr.join("bin").join(PACKAGE),
        usr.join("lib").join("clap").join("rawDAWg.clap"),
        usr.join("lib").join("vst3").join("rawDAWg.vst3").join("Contents").join("x86_64-linux").join("rawDAWg.so"),
    ];
    let stripped = strip_binaries(&elf)?;
    let debian = staging.join("DEBIAN");
    std::fs::create_dir_all(&debian)?;
    let installed_kib = dir_size(&usr)?.div_ceil(1024);
    std::fs::write(debian.join("control"), deb_control(installed_kib))?;
    std::fs::write(debian.join("md5sums"), md5sums(&staging)?)?;
    // executables and directories get conventional modes
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(usr.join("bin").join(PACKAGE), std::fs::Permissions::from_mode(0o755))?;
    }
    let deb = out_dir.join(format!("{name}.deb"));
    let _ = std::fs::remove_file(&deb);
    run(Command::new(&dpkg).args(["--build", "--root-owner-group"]).arg(&staging).arg(&deb))?;
    let mut produced = Produced { artifacts: vec![deb.clone()], staging: staging.clone(), warnings: Vec::new() };
    if !stripped {
        produced.warnings.push("strip not found: binaries ship unstripped".into());
    }
    if let Some(v) = which("desktop-file-validate") {
        let st = Command::new(v).arg(apps.join(format!("{PACKAGE}.desktop"))).status()?;
        if !st.success() {
            bail!("desktop entry failed validation");
        }
    } else {
        produced.warnings.push("desktop-file-validate not installed: desktop entry not validated".into());
    }
    match which("lintian") {
        Some(l) => {
            let out = Command::new(l).args(["--no-tag-display-limit", "--display-info"]).arg(&deb).output()?;
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            std::fs::write(out_dir.join("lintian.txt"), &text)?;
            // lintian exits 0 (or 1 when tags hit its fail-on level); anything else means it did not run
            if !matches!(out.status.code(), Some(0) | Some(1)) {
                bail!("lintian did not run ({}): {}", out.status, err.trim());
            }
            let tags = |level: &str| text.lines().filter(|l| l.starts_with(level)).map(str::to_owned).collect::<Vec<_>>();
            let errors = tags("E:");
            if !errors.is_empty() {
                bail!("lintian reported errors:\n{}", errors.join("\n"));
            }
            let warnings = tags("W:");
            let infos = tags("I:");
            produced.warnings.push(format!("lintian: 0 errors, {} warnings, {} info tags (report {})", warnings.len(), infos.len(), out_dir.join("lintian.txt").display()));
            produced.warnings.extend(warnings);
        }
        None => produced.warnings.push("lintian not installed: package not linted".into()),
    }
    produced.artifacts.push(checksums(&out_dir, &[deb])?);
    Ok(produced)
}

/// Strip staged ELF files the way Debian's `dh_strip` does (`--strip-unneeded` plus the
/// `.comment`/`.note` sections). Exported entry points (`clap_entry`, `GetPluginFactory`,
/// `ModuleEntry`) live in `.dynsym` and survive. The release profile keeps line tables for
/// profiling; packaged builds ship without them, so panic backtraces lose symbol names.
/// Returns false when no `strip` is available.
fn strip_binaries(files: &[PathBuf]) -> anyhow::Result<bool> {
    if !cfg!(target_os = "linux") {
        return Ok(true); // Windows debug info lives in separate PDBs, not in the binaries
    }
    let Some(strip) = which("strip") else { return Ok(false) };
    for f in files {
        run(Command::new(&strip).args(["--strip-unneeded", "--remove-section=.comment", "--remove-section=.note"]).arg(f))?;
    }
    Ok(true)
}

/// Copyright years from the first and last commit (falls back to the build year).
fn copyright_years(root: &Path) -> String {
    let year = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").current_dir(root).args(args).output().ok()?;
        let y = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_owned();
        (y.len() == 4).then_some(y)
    };
    let first = year(&["log", "--reverse", "--format=%cd", "--date=format:%Y"]);
    let last = year(&["log", "-1", "--format=%cd", "--date=format:%Y"]);
    match (first, last) {
        (Some(a), Some(b)) if a != b => format!("{a}-{b}"),
        (Some(a), _) | (_, Some(a)) => a,
        _ => "2026".into(),
    }
}

/// Machine-readable Debian copyright file with the full AGPL text from `LICENSE`.
/// The holder line names the project's contributors generically: the legal publisher
/// identity is an owner decision (CLAUDE.md) and is not invented here.
pub fn deb_copyright(root: &Path) -> anyhow::Result<String> {
    let license = std::fs::read_to_string(root.join("LICENSE")).context("reading LICENSE")?;
    let mut body = String::new();
    for line in license.lines() {
        let t = line.trim_end();
        body.push_str(if t.is_empty() { " ." } else { " " });
        if !t.is_empty() {
            body.push_str(t);
        }
        body.push('\n');
    }
    Ok(format!(
        "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\nUpstream-Name: {DISPLAY_NAME}\nSource: {HOMEPAGE}\n\nFiles: *\nCopyright: {} {DISPLAY_NAME} contributors\nLicense: AGPL-3.0-only\n\nLicense: AGPL-3.0-only\n{body}",
        copyright_years(root)
    ))
}

/// Debian changelog for the native package (one entry per packaged version).
pub fn deb_changelog(root: &Path) -> String {
    let date = Command::new("git")
        .current_dir(root)
        .args(["log", "-1", "--format=%cD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "Wed, 25 Nov 2026 00:00:00 +0000".into());
    format!(
        "{PACKAGE} ({deb_ver}) unstable; urgency=medium\n\n  * {DISPLAY_NAME} {ver} built from source. See /usr/share/doc/{PACKAGE}/README.md\n    for what this version contains, and docs/verification/open-gates.md in\n    its source for which release gates remain open.\n\n -- {MAINTAINER}  {date}\n",
        ver = version(),
        deb_ver = deb_version()
    )
}

/// `rawdawg(1)`: generated from the binary's own `--help`, so it never drifts from the CLI.
pub fn man_page(binary: &Path) -> anyhow::Result<String> {
    let out = Command::new(binary).arg("--help").output().with_context(|| format!("running {} --help", binary.display()))?;
    if !out.status.success() {
        bail!("{} --help failed", binary.display());
    }
    let help = String::from_utf8_lossy(&out.stdout);
    let mut roff = format!(
        ".TH RAWDAWG 1 \"\" \"{DISPLAY_NAME} {ver}\" \"User Commands\"\n.SH NAME\nrawdawg \\- {DISPLAY_NAME}, a native experimental digital audio workstation\n.SH SYNOPSIS\n.B rawdawg\n[\\fIOPTIONS\\fR]\n.SH DESCRIPTION\n{TAGLINE} Without options, opens the graphical editor. The options below render\nprojects headlessly, scan plug-ins and test audio devices.\n.SH OPTIONS\n.nf\n",
        ver = version()
    );
    for line in help.lines() {
        // escape roff: backslashes, and control characters at the start of a line
        let mut l = line.replace('\\', "\\e");
        if l.starts_with('.') || l.starts_with('\'') {
            l.insert_str(0, "\\&");
        }
        roff.push_str(&l);
        roff.push('\n');
    }
    roff.push_str(".fi\n.SH FILES\n.TP\n.I ~/.config/rawdawg/\nPreferences, plug-in catalog and recovery data.\n.TP\n.I /usr/share/doc/rawdawg/USER_GUIDE.md\nThe user guide.\n.SH SEE ALSO\nThe user guide and https://github.com/rawdawg-audio/rawDAWg\n");
    Ok(roff)
}

/// `gzip -9n` (no name, no timestamp: reproducible).
fn gzip_to(text: &str, path: &Path) -> anyhow::Result<()> {
    use std::io::Write;
    let gzip = which("gzip").ok_or_else(|| anyhow::anyhow!("gzip not found"))?;
    let mut child = Command::new(gzip).args(["-9n", "-c"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()?;
    child.stdin.take().context("gzip stdin")?.write_all(text.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("gzip failed");
    }
    std::fs::write(path, out.stdout)?;
    Ok(())
}

/// `DEBIAN/md5sums` for every regular file under the staging root (paths relative, no `./`).
fn md5sums(staging: &Path) -> anyhow::Result<String> {
    let md5 = which("md5sum").ok_or_else(|| anyhow::anyhow!("md5sum not found"))?;
    let mut files = Vec::new();
    let mut stack = vec![staging.join("usr")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let p = entry?.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                files.push(p.strip_prefix(staging)?.to_path_buf());
            }
        }
    }
    files.sort();
    let out = Command::new(md5).current_dir(staging).args(&files).output()?;
    if !out.status.success() {
        bail!("md5sum failed");
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn remove_empty_dirs(dir: &Path) -> anyhow::Result<bool> {
    let mut empty = true;
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            if remove_empty_dirs(&p)? {
                std::fs::remove_dir(&p)?;
            } else {
                empty = false;
            }
        } else {
            empty = false;
        }
    }
    Ok(empty)
}

fn copy_tree(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let p = entry?.path();
        let to = dst.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_tree(&p, &to)?;
        } else {
            std::fs::copy(&p, &to)?;
        }
    }
    Ok(())
}

/// Whether the output of `rawdawg --audio-backends` names ASIO.
pub fn lists_asio(backends: &str) -> bool {
    backends.lines().any(|l| l.trim().eq_ignore_ascii_case("ASIO"))
}

/// An official Windows package carries native ASIO support: ask the built binary itself (it
/// lists the audio systems compiled into it, touching no device) and refuse to package one
/// built without it (`--cfg rawdawg_no_asio`, or a build that lost the dependency).
pub fn require_asio(binary: &Path) -> anyhow::Result<()> {
    let out = Command::new(binary).arg("--audio-backends").output().with_context(|| format!("running {} --audio-backends", binary.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !lists_asio(&text) {
        bail!(
            "{} was built without ASIO support (it lists: {}). Windows packages must include it: build without `--cfg rawdawg_no_asio`, with LLVM and the ASIO SDK available (CONTRIBUTING.md).",
            binary.display(),
            text.split_whitespace().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(())
}

/// Windows payload directory shared by the MSI and the portable zip.
fn windows_payload(root: &Path, release: &Path, dir: &Path) -> anyhow::Result<()> {
    require_asio(&release.join(format!("{PACKAGE}.exe")))?;
    require_icon(&release.join(format!("{PACKAGE}.exe")))?;
    require_gui_program(&release.join(format!("{PACKAGE}.exe")))?;
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    std::fs::copy(release.join(format!("{PACKAGE}.exe")), dir.join(format!("{PACKAGE}.exe")))?;
    write_plugin_bundles(release, &dir.join("plugins").join("CLAP"), &dir.join("plugins").join("VST3"))?;
    write_common_docs(root, &dir.join("docs"))?;
    write_icon_png(&dir.join(format!("{PACKAGE}.png")), 256)?;
    std::fs::write(dir.join(format!("{PACKAGE}.ico")), app_icon::ICO)?;
    copy_tree(&root.join("fixtures").join("demo-song.rawdawg"), &dir.join("demos").join("demo-song.rawdawg"))?;
    Ok(())
}

/// Windows MSI through the WiX v4/v5 CLI (`wix`), from `packaging/windows/rawdawg.wxs`.
pub fn package_msi(root: &Path) -> anyhow::Result<Produced> {
    if !cfg!(target_os = "windows") {
        bail!("msi packaging runs on Windows only");
    }
    let wix = which("wix").ok_or_else(|| anyhow::anyhow!("WiX CLI not found: `dotnet tool install --global wix` (pinned version in .github/workflows/ci.yml)"))?;
    let release = build_release(root)?;
    let out_dir = root.join("target").join("package");
    let payload = out_dir.join("windows-payload");
    windows_payload(root, &release, &payload)?;
    let msi = out_dir.join(format!("{PACKAGE}-{}-x86_64.msi", version()));
    run(Command::new(wix)
        .args(["build", "-arch", "x64", "-o"])
        .arg(&msi)
        .arg("-d")
        .arg(format!("Payload={}", payload.display()))
        .arg("-d")
        .arg(format!("Version={}", msi_version()))
        .arg(root.join("packaging").join("windows").join("rawdawg.wxs")))?;
    let mut produced = Produced { artifacts: vec![msi.clone()], staging: payload, warnings: vec!["unsigned MSI (signing is an owner decision)".into()] };
    produced.artifacts.push(checksums(&out_dir, &[msi])?);
    Ok(produced)
}

/// Portable Windows directory + zip (no installer, no registry).
pub fn package_portable(root: &Path) -> anyhow::Result<Produced> {
    if !cfg!(target_os = "windows") {
        bail!("portable packaging runs on Windows only");
    }
    let release = build_release(root)?;
    let out_dir = root.join("target").join("package");
    let dir = out_dir.join(format!("{PACKAGE}-{}-x86_64", version()));
    windows_payload(root, &release, &dir)?;
    std::fs::write(
        dir.join("PORTABLE.txt"),
        format!(
            "{DISPLAY_NAME} portable build. Run {PACKAGE}.exe from this folder; preferences live in %APPDATA%\\{PACKAGE}. Copy plugins\\CLAP and plugins\\VST3 into your plugin folders to use the exports in other hosts.\n"
        ),
    )?;
    let zip = out_dir.join(format!("{PACKAGE}-{}-x86_64.zip", version()));
    let _ = std::fs::remove_file(&zip);
    run(Command::new("powershell").args(["-NoProfile", "-Command"]).arg(format!("Compress-Archive -Path '{}' -DestinationPath '{}' -Force", dir.display(), zip.display())))?;
    let mut produced = Produced { artifacts: vec![zip.clone()], staging: dir, warnings: Vec::new() };
    produced.artifacts.push(checksums(&out_dir, &[zip])?);
    Ok(produced)
}

pub fn package(root: &Path, format: Format) -> anyhow::Result<Produced> {
    match format {
        Format::Deb => package_deb(root),
        Format::Msi => package_msi(root),
        Format::Portable => package_portable(root),
    }
}

// ---------------------------------------------------------------------------------------------
// SHA-256 (self-contained; keeps xtask free of an extra dependency)

struct Sha256 {
    state: [u32; 8],
    buf: Vec<u8>,
    len: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self { state: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19], buf: Vec::new(), len: 0 }
    }
    fn update(&mut self, data: &[u8]) {
        self.len += data.len() as u64;
        self.buf.extend_from_slice(data);
        while self.buf.len() >= 64 {
            let block: [u8; 64] = self.buf[..64].try_into().unwrap();
            self.compress(&block);
            self.buf.drain(..64);
        }
    }
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }
    fn hex(mut self) -> String {
        let bits = self.len * 8;
        let mut pad = vec![0x80u8];
        while (self.buf.len() + pad.len()) % 64 != 56 {
            pad.push(0);
        }
        pad.extend_from_slice(&bits.to_be_bytes());
        let total = self.len;
        self.update(&pad);
        self.len = total;
        self.state.iter().map(|w| format!("{w:08x}")).collect()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn package_versions_follow_each_format_rules() {
        // the build's own version is plain x.y.z unless a release stamped a pre-release
        let v = version();
        assert_eq!(deb_version(), v.replacen('-', "~", 1));
        assert!(msi_version().split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())), "{}", msi_version());
        assert!(v.starts_with(msi_version()));
        assert!(deb_control(1).contains(&format!("Version: {}\n", deb_version())));
    }

    #[test]
    fn an_msi_replaces_an_installed_build_of_the_same_version() {
        // a release candidate and its final release have the same MSI version (`msi_version`): with
        // WiX's default Windows installs the one beside the other (issue #108). CI installs both
        // on Windows (packaging/windows/test-upgrade.ps1)
        let wxs = include_str!("../../packaging/windows/rawdawg.wxs");
        let upgrades: Vec<&str> = wxs.split("<MajorUpgrade").skip(1).map(|rest| rest.split('>').next().unwrap()).collect();
        assert_eq!(upgrades.len(), 1, "{upgrades:?}");
        assert!(upgrades[0].contains(" AllowSameVersionUpgrades=\"yes\" "), "{upgrades:?}");
        assert!(!upgrades[0].contains("AllowDowngrades"), "an older version is still refused: {upgrades:?}");
        // the upgrade finds the installed build by this code, which must never change
        assert!(wxs.contains("UpgradeCode=\"7A57D4A6-0A01-4B00-9F2C-B0A53E110001\""));
    }

    #[test]
    fn checksums_from_separate_package_runs_accumulate() {
        let dir = std::env::temp_dir().join(format!("rawdawg-sums-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (msi, zip) = (dir.join("a.msi"), dir.join("a.zip"));
        std::fs::write(&msi, b"msi").unwrap();
        std::fs::write(&zip, b"zip").unwrap();
        checksums(&dir, std::slice::from_ref(&msi)).unwrap();
        let path = checksums(&dir, std::slice::from_ref(&zip)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("  a.msi\n") && text.contains("  a.zip\n"));
        // rebuilding a package replaces its entry; entries of deleted files are dropped
        std::fs::write(&zip, b"zip2").unwrap();
        std::fs::remove_file(&msi).unwrap();
        let text = std::fs::read_to_string(checksums(&dir, std::slice::from_ref(&zip)).unwrap()).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.starts_with(&format!("{}  a.zip", {
            let mut h = Sha256::new();
            h.update(b"zip2");
            h.hex()
        })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn a_windows_package_needs_asio_in_the_binary_and_the_notices_name_the_sdk() {
        // what `rawdawg --audio-backends` prints on an official Windows build, and without ASIO
        assert!(lists_asio("WASAPI\r\nASIO\r\n"));
        assert!(lists_asio("ASIO\n"));
        assert!(!lists_asio("WASAPI\n"));
        assert!(!lists_asio(""));
        assert!(!lists_asio("ASIO4ALL\n"), "only the audio system's own name counts");
        // a binary that does not list it is refused (here: one that cannot even be run)
        assert!(require_asio(Path::new("no-such-rawdawg-binary")).is_err());
        let notice = asio_notice();
        for needle in ["ASIO SDK 2.3.4", "General Public License version 3", "trademark and software of Steinberg Media Technologies GmbH"] {
            assert!(notice.contains(needle), "{needle}");
        }
    }

    #[test]
    fn sha256_matches_known_vectors() {
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(h.hex(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let mut h = Sha256::new();
        h.update(b"");
        assert_eq!(h.hex(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        let mut h = Sha256::new();
        let data = vec![b'a'; 1_000_000];
        h.update(&data[..500_000]);
        h.update(&data[500_000..]);
        assert_eq!(h.hex(), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn desktop_entry_and_mime_name_the_product() {
        let d = desktop_entry();
        assert!(d.contains("Name=rawDAWg") && d.contains("Exec=rawdawg --open %f") && d.contains(MIME_PROJECT) && d.contains(MIME_PRESET));
        let m = mime_xml();
        assert!(m.contains("project.rawdawg") && m.contains("*.rawdawgpreset"));
        let c = deb_control(1234);
        assert!(c.starts_with("Package: rawdawg\n") && c.contains("Architecture: amd64") && c.contains("Installed-Size: 1234"));
        let description: Vec<&str> = c.lines().skip_while(|l| !l.starts_with("Description: ")).skip(1).collect();
        assert!(!description.is_empty() && description.iter().all(|l| l.starts_with(' ') && l.chars().count() <= 80), "Debian: extended description lines fit 80 columns");
        let synopsis = c.lines().find(|l| l.starts_with("Description: ")).unwrap();
        assert!(!synopsis.to_lowercase().starts_with("description: rawdawg"), "Debian: the synopsis must not start with the package name");
        assert!(!m.contains("project.json"), "never claim generic project.json files");
    }

    /// A master with no two neighbouring pixels alike, so any resampling of the full-size entry
    /// would show.
    fn test_master(size: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(size, size, |x, y| image::Rgba([(x * 7 + y) as u8, (y * 13 + x * 3) as u8, (x ^ y) as u8, 255]))
    }

    #[test]
    fn the_icon_is_made_from_a_square_master_of_at_least_256_px_without_upscaling() {
        let master = test_master(256);
        let ico = ico_from_master(&master).unwrap();
        assert_eq!(ico, ico_from_master(&master).unwrap(), "the same master gives the same bytes");
        let entries = app_icon::entries(&ico).unwrap();
        assert_eq!(entries.iter().map(|e| e.size).collect::<Vec<_>>(), app_icon::SIZES);
        let full = image::load_from_memory(entries.last().unwrap().png).unwrap().into_rgba8();
        assert!(full == master, "the 256 px entry is the master's own pixels");
        let small = image::load_from_memory(entries[0].png).unwrap().into_rgba8();
        assert_eq!(small.dimensions(), (16, 16));
        let large = ico_from_master(&test_master(512)).unwrap();
        let canonical = app_icon::entries(&large).unwrap().last().unwrap().png;
        let canonical = image::load_from_memory(canonical).unwrap().into_rgba8();
        assert_eq!(canonical.dimensions(), (256, 256), "a larger master is reduced to 256");
        assert!(ico_from_master(&canonical).unwrap() == large, "an ICO made from a larger master is remade byte for byte from its own 256 px entry");
        let small_master = ico_from_master(&test_master(128)).unwrap_err().to_string();
        assert!(small_master.contains("at least 256×256"), "{small_master}");
        let oblong = ico_from_master(&image::RgbaImage::new(256, 300)).unwrap_err().to_string();
        assert!(oblong.contains("must be square"), "{oblong}");
    }

    #[test]
    fn the_committed_icon_is_exactly_what_xtask_icon_makes_from_its_own_master() {
        // the 256 px entry is the owner's master (never resampled), so regenerating from it must
        // reproduce the committed file byte for byte: no hand-edited or stale entry
        let master = image::load_from_memory(icon_png(256).unwrap()).unwrap().into_rgba8();
        assert_eq!(master.dimensions(), (256, 256));
        assert!(ico_from_master(&master).unwrap() == app_icon::ICO, "run `cargo xtask icon --source <master>` and commit assets/icons/favicon.ico");
    }

    #[test]
    fn packages_install_the_committed_icon_entries_as_they_are() {
        let dir = std::env::temp_dir().join(format!("rawdawg-icon-{}", std::process::id()));
        for size in app_icon::SIZES {
            let path = dir.join(format!("{size}.png"));
            write_icon_png(&path, size).unwrap();
            assert!(std::fs::read(&path).unwrap() == app_icon::png(size).unwrap(), "{size} px");
        }
        assert!(write_icon_png(&dir.join("20.png"), 20).unwrap_err().to_string().contains("no 20 px entry"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_exe_without_the_icon_resource_is_refused() {
        let icon = validated_icon().unwrap();
        let images = |ids: &[u16]| ids.iter().zip(&icon).map(|(&id, e)| (RT_ICON, id, e.png.to_vec())).collect::<Vec<_>>();
        let ids: Vec<u16> = (1..=icon.len() as u16).collect();
        let group = |entries: &[(u32, u16, usize)]| (RT_GROUP_ICON, app_icon::RESOURCE_ID, grp_icon_dir(entries));
        let full_group = group(&icon.iter().zip(&ids).map(|(e, &id)| (e.size, id, e.png.len())).collect::<Vec<_>>());

        // what rc.exe writes: the images and the group listing them
        let mut good = images(&ids);
        good.push(full_group.clone());
        let exe = test_pe(&good, b"code");
        assert_eq!(exe_icon(&exe).unwrap().iter().map(|e| e.0).collect::<Vec<_>>(), app_icon::SIZES);
        check_exe_icon(&exe).unwrap();

        // the window icon's bytes are in the image (include_bytes!), but no resource group
        let err = check_exe_icon(&test_pe(&[], app_icon::ICO)).unwrap_err().to_string();
        assert!(err.contains("no resource table"), "{err}");
        let err = check_exe_icon(&test_pe(&images(&ids), app_icon::ICO)).unwrap_err().to_string();
        assert!(err.contains("no icon group 1"), "{err}");
        let mut other_id = images(&ids);
        other_id.push((RT_GROUP_ICON, 2, full_group.2.clone()));
        let err = check_exe_icon(&test_pe(&other_id, b"")).unwrap_err().to_string();
        assert!(err.contains("icon groups [2]"), "{err}");

        // the right group 1, but another group Explorer would show first: a named one (named
        // entries come first in the table), or a second numbered one
        let named = [(RT_GROUP_ICON, "AAA", grp_icon_dir(&[(256, 7, icon[6].png.len())]))];
        let err = check_exe_icon(&test_pe_named(&good, &named, b"")).unwrap_err().to_string();
        assert!(err.contains(r#"icon groups ["AAA", 1]"#), "{err}");
        let mut two = good.clone();
        two.push((RT_GROUP_ICON, 2, full_group.2.clone()));
        let err = check_exe_icon(&test_pe(&two, b"")).unwrap_err().to_string();
        assert!(err.contains("icon groups [1, 2]"), "{err}");
        // one group 1 but a second language version Windows may pick instead: of the group, or of
        // an image; and a single version in another language (any one language is fine)
        let in_lang = |res: &[(u16, u16, Vec<u8>)], lang: u16| res.iter().map(|r| (r.0, r.1, lang, r.2.clone())).collect::<Vec<_>>();
        let mut other_art = in_lang(&good, 0x409);
        other_art.push((RT_GROUP_ICON, 1, 0x411, grp_icon_dir(&[(256, 99, icon[0].png.len())])));
        other_art.push((RT_ICON, 99, 0x411, icon[0].png.to_vec()));
        let err = check_exe_icon(&test_pe_langs(&other_art, b"")).unwrap_err().to_string();
        assert!(err.contains("icon group 1 has 2 language versions [0x0409, 0x0411]"), "{err}");
        let mut other_image = in_lang(&good, 0x409);
        other_image.push((RT_ICON, 3, 0x411, icon[0].png.to_vec()));
        let err = check_exe_icon(&test_pe_langs(&other_image, b"")).unwrap_err().to_string();
        assert!(err.contains("icon image 3 has 2 language versions"), "{err}");
        check_exe_icon(&test_pe_langs(&in_lang(&good, 0x411), b"")).unwrap();
        check_exe_icon(&test_pe_langs(&in_lang(&good, 0), b"")).unwrap();
        // a named resource of another type changes nothing
        check_exe_icon(&test_pe_named(&good, &[(24, "MANIFEST", b"<assembly/>".to_vec())], b"")).unwrap();

        // a group whose images are missing, wrong or incomplete
        let err = check_exe_icon(&test_pe(std::slice::from_ref(&full_group), b"")).unwrap_err().to_string();
        assert!(err.contains("lists image 1, which is missing"), "{err}");
        let mut only_large = images(&ids);
        only_large.push(group(&[(256, 7, icon[6].png.len())]));
        let err = check_exe_icon(&test_pe(&only_large, b"")).unwrap_err().to_string();
        assert!(err.contains("holds [256] px"), "{err}");
        let mut swapped = images(&ids);
        swapped[0].2 = icon[1].png.to_vec();
        swapped.push(group(&icon.iter().zip(&ids).map(|(e, &id)| (e.size, id, if id == 1 { icon[1].png.len() } else { e.png.len() })).collect::<Vec<_>>()));
        assert!(check_exe_icon(&test_pe(&swapped, b"")).unwrap_err().to_string().contains("not the committed icon's"));
        let mut short = good.clone();
        short.last_mut().unwrap().2.truncate(6 + 14 * 3);
        assert!(check_exe_icon(&test_pe(&short, b"")).unwrap_err().to_string().contains("truncated"));

        // not a PE at all, even with the image inside
        let mut raw = b"MZ".to_vec();
        raw.extend_from_slice(app_icon::ICO);
        assert!(check_exe_icon(&raw).unwrap_err().to_string().contains("not a 64-bit Windows executable"));

        let dir = std::env::temp_dir().join(format!("rawdawg-exe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.exe");
        std::fs::write(&plain, test_pe(&images(&ids), app_icon::ICO)).unwrap();
        assert!(format!("{:#}", require_icon(&plain).unwrap_err()).contains("does not carry the rawDAWg icon resource"));
        let with = dir.join("with.exe");
        std::fs::write(&with, &exe).unwrap();
        require_icon(&with).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_program_that_opens_a_terminal_is_refused() {
        let exe = std::env::temp_dir().join(format!("rawdawg-subsystem-{}.exe", std::process::id()));
        let check = |subsystem: u8| {
            let mut pe = test_pe(&[], b"code");
            pe[0x58 + 68] = subsystem; // in the optional header
            std::fs::write(&exe, pe).unwrap();
            require_gui_program(&exe).map_err(|e| e.to_string())
        };
        assert_eq!(check(2), Ok(()));
        assert!(check(3).unwrap_err().contains("not a Windows GUI program (subsystem 3)"));
        std::fs::remove_file(&exe).unwrap();
    }

    /// A GRPICONDIR (the RT_GROUP_ICON resource rc.exe writes) listing (size, image id, bytes).
    fn grp_icon_dir(entries: &[(u32, u16, usize)]) -> Vec<u8> {
        let mut out = vec![0, 0, 1, 0];
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(size, id, len) in entries {
            let dim = if size >= 256 { 0 } else { size as u8 };
            out.extend_from_slice(&[dim, dim, 0, 0, 1, 0, 32, 0]);
            out.extend_from_slice(&(len as u32).to_le_bytes());
            out.extend_from_slice(&id.to_le_bytes());
        }
        out
    }

    /// A minimal 64-bit PE image with `rdata` in a `.rdata` section (where an exe keeps
    /// `include_bytes!` data) and `resources` ((type, id, data), one language each) in `.rsrc`.
    fn test_pe(resources: &[(u16, u16, Vec<u8>)], rdata: &[u8]) -> Vec<u8> {
        test_pe_named(resources, &[], rdata)
    }

    /// [`test_pe`] with named resources too ((type, name, data)), as rc.exe writes `AAA ICON …`.
    fn test_pe_named(resources: &[(u16, u16, Vec<u8>)], named: &[(u16, &str, Vec<u8>)], rdata: &[u8]) -> Vec<u8> {
        let all: Vec<TestRes<'_>> = named.iter().map(|r| (r.0, Err(r.1), 0x409, &r.2[..])).chain(resources.iter().map(|r| (r.0, Ok(r.1), 0x409, &r.2[..]))).collect();
        test_pe_from(&all, rdata)
    }

    /// [`test_pe`] with each resource's language ((type, id, language, data)): one entry per
    /// (type, id) in the table, with a language directory listing every language given for it.
    fn test_pe_langs(resources: &[(u16, u16, u16, Vec<u8>)], rdata: &[u8]) -> Vec<u8> {
        let all: Vec<TestRes<'_>> = resources.iter().map(|r| (r.0, Ok(r.1), r.2, &r.3[..])).collect();
        test_pe_from(&all, rdata)
    }

    /// A resource for the PE builder: type, `Ok(id)` or `Err(name)`, language, data.
    type TestRes<'a> = (u16, Result<u16, &'a str>, u16, &'a [u8]);

    fn test_pe_from(resources: &[TestRes<'_>], rdata: &[u8]) -> Vec<u8> {
        let up = |n: usize, a: usize| n.div_ceil(a).max(1) * a;
        let rsrc_va = 0x1000 + up(rdata.len(), 0x1000);
        let rsrc = test_rsrc(resources, rsrc_va as u32);
        let mut pe = vec![0u8; 0x200];
        pe[..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        let put16 = |pe: &mut Vec<u8>, at: usize, v: u16| pe[at..at + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |pe: &mut Vec<u8>, at: usize, v: u32| pe[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let (file, opt) = (0x44, 0x58);
        put16(&mut pe, file, 0x8664);
        put16(&mut pe, file + 2, 2);
        put16(&mut pe, file + 16, 240);
        put16(&mut pe, file + 18, 0x22);
        put16(&mut pe, opt, 0x20b);
        put32(&mut pe, opt + 32, 0x1000);
        put32(&mut pe, opt + 36, 0x200);
        put32(&mut pe, opt + 56, (rsrc_va + up(rsrc.len(), 0x1000)) as u32);
        put32(&mut pe, opt + 60, 0x200);
        put32(&mut pe, opt + 108, 16);
        if !resources.is_empty() {
            put32(&mut pe, opt + 128, rsrc_va as u32);
            put32(&mut pe, opt + 132, rsrc.len() as u32);
        }
        let rdata_raw = 0x200;
        let rsrc_raw = rdata_raw + up(rdata.len(), 0x200);
        for (i, (name, va, data, raw)) in [(b".rdata\0\0", 0x1000, rdata, rdata_raw), (b".rsrc\0\0\0", rsrc_va, &rsrc[..], rsrc_raw)].into_iter().enumerate() {
            let h = opt + 240 + 40 * i;
            pe[h..h + 8].copy_from_slice(name);
            put32(&mut pe, h + 8, data.len() as u32);
            put32(&mut pe, h + 12, va as u32);
            put32(&mut pe, h + 16, up(data.len(), 0x200) as u32);
            put32(&mut pe, h + 20, raw as u32);
            put32(&mut pe, h + 36, 0x4000_0040);
            pe.resize(raw, 0);
            pe.extend_from_slice(data);
            pe.resize(raw + up(data.len(), 0x200), 0);
        }
        pe
    }

    /// A `.rsrc` section at `va`: type → name or id → language directories (named entries
    /// first, as in a real table), data entries, names, data.
    fn test_rsrc(resources: &[TestRes<'_>], va: u32) -> Vec<u8> {
        let mut kinds: Vec<u16> = resources.iter().map(|r| r.0).collect();
        kinds.sort_unstable();
        kinds.dedup();
        // the (type, name) slots in order, named first, each with the resources of its languages
        let mut slots: Vec<(u16, Result<u16, &str>, Vec<usize>)> = Vec::new();
        for named in [true, false] {
            for (i, r) in resources.iter().enumerate().filter(|(_, r)| r.1.is_err() == named) {
                match slots.iter_mut().find(|s| s.0 == r.0 && s.1 == r.1) {
                    Some(s) => s.2.push(i),
                    None => slots.push((r.0, r.1, vec![i])),
                }
            }
        }
        let dir_len = |n: usize| 16 + 8 * n;
        let of_kind = |k: u16| slots.iter().enumerate().filter(move |(_, s)| s.0 == k).map(|(i, _)| i);
        let mut kind_dirs = Vec::new();
        let mut at = dir_len(kinds.len());
        for &k in &kinds {
            kind_dirs.push(at);
            at += dir_len(of_kind(k).count());
        }
        let mut lang_dirs = Vec::new();
        for s in &slots {
            lang_dirs.push(at);
            at += dir_len(s.2.len());
        }
        let data_entries: Vec<usize> = (0..resources.len()).map(|i| at + 16 * i).collect();
        at += 16 * resources.len();
        let mut names = vec![0; slots.len()];
        for (i, s) in slots.iter().enumerate() {
            if let Err(name) = s.1 {
                at = at.next_multiple_of(2);
                names[i] = at;
                at += 2 + 2 * name.encode_utf16().count();
            }
        }
        let mut blobs = Vec::new();
        for r in resources {
            at = at.next_multiple_of(8);
            blobs.push(at);
            at += r.3.len();
        }
        let mut out = vec![0u8; at];
        let dir = |out: &mut Vec<u8>, pos: usize, entries: &[(u32, u32)]| {
            let named = entries.iter().filter(|e| e.0 & 0x8000_0000 != 0).count();
            out[pos + 12..pos + 14].copy_from_slice(&(named as u16).to_le_bytes());
            out[pos + 14..pos + 16].copy_from_slice(&((entries.len() - named) as u16).to_le_bytes());
            for (i, (name, off)) in entries.iter().enumerate() {
                out[pos + 16 + 8 * i..pos + 20 + 8 * i].copy_from_slice(&name.to_le_bytes());
                out[pos + 20 + 8 * i..pos + 24 + 8 * i].copy_from_slice(&off.to_le_bytes());
            }
        };
        const HIGH: u32 = 0x8000_0000;
        dir(&mut out, 0, &kinds.iter().zip(&kind_dirs).map(|(&k, &d)| (u32::from(k), d as u32 | HIGH)).collect::<Vec<_>>());
        for (&k, &d) in kinds.iter().zip(&kind_dirs) {
            let entries: Vec<(u32, u32)> = of_kind(k)
                .map(|i| {
                    let name = match slots[i].1 {
                        Ok(id) => u32::from(id),
                        Err(_) => names[i] as u32 | HIGH,
                    };
                    (name, lang_dirs[i] as u32 | HIGH)
                })
                .collect();
            dir(&mut out, d, &entries);
        }
        for (i, s) in slots.iter().enumerate() {
            if let Err(name) = s.1 {
                let units: Vec<u16> = name.encode_utf16().collect();
                out[names[i]..names[i] + 2].copy_from_slice(&(units.len() as u16).to_le_bytes());
                for (j, u) in units.iter().enumerate() {
                    out[names[i] + 2 + 2 * j..names[i] + 4 + 2 * j].copy_from_slice(&u.to_le_bytes());
                }
            }
            dir(&mut out, lang_dirs[i], &s.2.iter().map(|&r| (u32::from(resources[r].2), data_entries[r] as u32)).collect::<Vec<_>>());
        }
        for (i, r) in resources.iter().enumerate() {
            out[data_entries[i]..data_entries[i] + 4].copy_from_slice(&(va + blobs[i] as u32).to_le_bytes());
            out[data_entries[i] + 4..data_entries[i] + 8].copy_from_slice(&(r.3.len() as u32).to_le_bytes());
            out[blobs[i]..blobs[i] + r.3.len()].copy_from_slice(r.3);
        }
        out
    }
}
