//! Which velocity setting belongs to which MIDI input port (ADR 0023).
//!
//! Every port has its own live setting and monitor. What is kept across restarts and
//! reconnections belongs to a **unit**, one physical device: a port that appears gets the
//! setting of a known unit only when no other setting could be meant. Otherwise it plays
//! unadjusted until the user says which setting is its own ([`VelocityBook::choose`]). How many
//! units are missing never tells which unit is present, and a match by the name alone never
//! costs the unit it may be wrong about its setting ([`VelocityBook::set`]).

use crate::velocity::{VelocityAdjust, VelocityCell, without_alsa_address};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// The velocity setting of one device as kept between sessions.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedVelocity {
    /// The device's name, without what changes when it is plugged in again.
    pub name: String,
    /// The port it was last seen at, where that identifies the unit (not on Linux, whose ALSA
    /// addresses follow the order devices are plugged in).
    pub port: Option<String>,
    pub adjust: VelocityAdjust,
}

/// Names one kept setting for as long as rawDAWg runs, whatever else is kept or comes into use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeptId(u64);

/// One physical device, as far as it can be told from others.
struct Unit {
    id: KeptId,
    name: String,
    port: Option<String>,
    adjust: VelocityAdjust,
    /// It is the device at `port` now.
    here: bool,
    /// It was matched by its name alone, being the only port of it: when a second one appears,
    /// either may be this unit.
    assumed: bool,
    /// The unit it was assumed to be until its setting was changed: the user has not said yet
    /// whether it is.
    instead_of: Option<KeptId>,
}

/// A port as long as one device is at it.
struct PortState {
    arrival: u64,
    /// The live setting and the monitor.
    cell: Arc<VelocityCell>,
}

pub(crate) struct VelocityBook {
    /// Whether a port id names the same unit in every session (the device interface path on
    /// Windows), rather than an address given in the order devices are plugged in (ALSA).
    stable_ids: bool,
    units: Vec<Unit>,
    /// By port id.
    ports: HashMap<String, PortState>,
    /// The ports present now: (id, device name).
    present: Vec<(String, String)>,
    /// The names several ports had at once in this session: a name alone says nothing about them.
    several: BTreeSet<String>,
    /// Counts the units and arrivals, so each has a number no other had.
    serial: u64,
}

impl Default for VelocityBook {
    fn default() -> Self {
        Self { stable_ids: !cfg!(target_os = "linux"), units: Vec::new(), ports: HashMap::new(), present: Vec::new(), several: BTreeSet::new(), serial: 0 }
    }
}

impl VelocityBook {
    #[cfg(any(test, feature = "test-util"))]
    pub fn set_stable_ids(&mut self, stable: bool) {
        self.stable_ids = stable;
    }

    /// The device's name: the port's, less its ALSA address.
    fn device_name(&self, port_name: &str) -> String {
        if self.stable_ids { port_name } else { without_alsa_address(port_name) }.to_owned()
    }

    fn unit(&self, port: &str) -> Option<&Unit> {
        self.units.iter().find(|u| u.here && u.port.as_deref() == Some(port))
    }

    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    fn port(&mut self, port: &str) -> &PortState {
        let arrival = self.next_serial();
        self.ports.entry(port.to_owned()).or_insert_with(|| PortState { arrival, cell: Arc::default() })
    }

    /// The live setting of a port, shared with its device thread.
    pub fn cell(&mut self, port: &str) -> &Arc<VelocityCell> {
        &self.port(port).cell
    }

    /// Which device is at the port now: another number for each that comes.
    pub fn arrival(&self, port: &str) -> Option<u64> {
        self.ports.get(port).map(|p| p.arrival)
    }

    /// Another unit, at `port` now.
    fn add(&mut self, name: String, port: &str, adjust: VelocityAdjust, instead_of: Option<KeptId>) {
        let id = KeptId(self.next_serial());
        self.units.push(Unit { id, name, port: Some(port.to_owned()), adjust, here: true, assumed: false, instead_of });
    }

    /// The settings kept from the last session, in place of everything known so far.
    pub fn load(&mut self, saved: Vec<SavedVelocity>) {
        self.units.clear();
        for s in saved {
            let id = KeptId(self.next_serial());
            self.units.push(Unit { id, name: s.name, port: s.port, adjust: s.adjust, here: false, assumed: false, instead_of: None });
        }
        self.resolve();
    }

    /// The ports present now, as (id, port name). Called before a port that came back is opened,
    /// so its first note already has the setting it should.
    pub fn set_present(&mut self, ports: &[(String, String)]) {
        self.update(ports.iter().map(|(id, name)| (id.clone(), self.device_name(name))).collect());
    }

    /// A port that is about to be opened, which the last scan may not have seen, or have seen as
    /// another device.
    pub fn arrived(&mut self, id: &str, port_name: &str) {
        let port = (id.to_owned(), self.device_name(port_name));
        if !self.present.contains(&port) {
            let mut now = self.present.clone();
            now.retain(|(p, _)| p != id);
            now.push(port);
            self.update(now);
        }
    }

    fn update(&mut self, now: Vec<(String, String)>) {
        // another device at the same address gets a setting and a monitor of its own
        let before = std::mem::replace(&mut self.present, now);
        let present = &self.present;
        self.ports.retain(|id, _| present.iter().any(|p| p.0 == *id && before.contains(p)));
        for u in &mut self.units {
            u.here &= present.iter().any(|(id, name)| u.port.as_ref() == Some(id) && u.name == *name);
        }
        for (i, (_, name)) in self.present.iter().enumerate() {
            if self.present[..i].iter().any(|(_, n)| n == name) {
                self.several.insert(name.clone());
            }
        }
        // (of a unit that went, only what would be kept for the next session matters)
        let kept: Vec<bool> = self.units.iter().map(|u| u.here || self.kept(u)).collect();
        let mut kept = kept.into_iter();
        self.units.retain(|_| kept.next().unwrap_or(true));
        self.resolve();
    }

    /// The settings a port of this name with no unit could have: those of the units that are not
    /// here, and of one here by its name alone.
    fn candidates(&self, name: &str) -> Vec<VelocityAdjust> {
        self.units.iter().filter(|u| u.name == name && (!u.here || u.assumed)).map(|u| u.adjust).collect()
    }

    /// The port is a unit with this setting. Where a port id names the unit, always a unit of its
    /// own: one kept for another port may be another device, with the same setting or not, and
    /// stays that port's. Elsewhere the kept units of one name and setting are alike, and one of
    /// them is taken.
    fn claim(&mut self, port: &str, name: &str, adjust: VelocityAdjust, assumed: bool) {
        match self.units.iter_mut().find(|u| !self.stable_ids && !u.here && u.name == name && u.adjust == adjust) {
            Some(u) => (u.port, u.here, u.assumed, u.instead_of) = (Some(port.to_owned()), true, assumed, None),
            None => self.add(name.to_owned(), port, adjust, None),
        }
    }

    /// Match the ports that have no unit with the units that are not here.
    fn resolve(&mut self) {
        for (id, name) in self.present.clone() {
            if self.unit(&id).is_some() {
                continue;
            }
            if self.stable_ids
                && let Some(u) = self.units.iter_mut().find(|u| u.port.as_ref() == Some(&id) && u.name == name)
            {
                u.here = true;
                continue;
            }
            let candidates = self.candidates(&name);
            if candidates.iter().all(|a| a.is_default()) {
                // whichever it is, known or new
                self.claim(&id, &name, VelocityAdjust::default(), false);
            } else if !self.stable_ids && !self.several.contains(&name) && candidates.len() == 1 {
                // the only port of its name, and one unit kept for it (two with equal settings
                // are two: it may be neither)
                self.claim(&id, &name, candidates[0], true);
            }
            // else the user says which (`choose`)
        }
        for (id, _) in self.present.clone() {
            let adjust = self.unit(&id).map(|u| u.adjust).unwrap_or_default();
            self.cell(&id).set(adjust);
        }
    }

    /// Change the setting of the device at `port`. A unit it was only assumed to be keeps its own
    /// (it may be away): the device gets another, until the user says it is the same
    /// ([`Self::in_doubt`]) or gives it the kept setting back.
    pub fn set(&mut self, port: &str, adjust: VelocityAdjust) {
        if let Some(i) = self.units.iter().position(|u| u.here && u.port.as_deref() == Some(port)) {
            let before = self.units[i].instead_of;
            if self.units[i].adjust == adjust {
                return;
            } else if self.units[i].assumed {
                let u = &mut self.units[i];
                (u.here, u.assumed) = (false, false);
                let (id, name) = (u.id, u.name.clone());
                self.add(name, port, adjust, Some(id));
            } else if let Some(u) = self.units.iter_mut().find(|u| Some(u.id) == before && !u.here && u.adjust == adjust) {
                (u.port, u.here, u.assumed) = (Some(port.to_owned()), true, true);
                self.units.remove(i);
            } else {
                self.units[i].adjust = adjust;
            }
        } else if let Some((_, name)) = self.present.iter().find(|(id, _)| id == port).cloned() {
            self.add(name, port, adjust, None);
            self.resolve();
        }
        if let Some(p) = self.ports.get(port) {
            p.cell.set(adjust);
        }
    }

    /// The kept setting this port's device was assumed to have before its own was changed, while
    /// the user has not said whether it is that device: [`Self::forget`] it (the same one), or
    /// [`Self::keep_both`].
    pub fn in_doubt(&self, port: &str) -> Option<(KeptId, SavedVelocity)> {
        let id = self.unit(port)?.instead_of?;
        self.units.iter().find(|u| u.id == id && !u.here).map(|u| (id, self.as_saved(u)))
    }

    /// The device at this port is another one than [`Self::in_doubt`].
    pub fn keep_both(&mut self, port: &str) {
        if let Some(u) = self.units.iter_mut().find(|u| u.here && u.port.as_deref() == Some(port)) {
            u.instead_of = None;
        }
    }

    pub fn get(&self, port: &str) -> VelocityAdjust {
        self.ports.get(port).map(|p| p.cell.get()).unwrap_or_default()
    }

    pub fn last(&self, port: &str) -> Option<(u8, u8)> {
        self.ports.get(port)?.cell.last()
    }

    /// The settings that could be this port's, when that cannot be told: those kept for units it
    /// may be, and the default (another unit). Empty once it is known.
    pub fn choices(&self, port: &str) -> Vec<VelocityAdjust> {
        let Some((_, name)) = self.present.iter().find(|(id, _)| id == port) else { return Vec::new() };
        if self.unit(port).is_some() {
            return Vec::new();
        }
        let mut out: Vec<VelocityAdjust> = Vec::new();
        for a in self.candidates(name) {
            if !a.is_default() && !out.contains(&a) {
                out.push(a);
            }
        }
        out.push(VelocityAdjust::default());
        out
    }

    /// The user's answer to [`Self::choices`], for this port only: it says nothing about which
    /// units the other ports are.
    pub fn choose(&mut self, port: &str, adjust: VelocityAdjust) {
        if self.unit(port).is_some() {
            return;
        }
        let Some((_, name)) = self.present.iter().find(|(id, _)| id == port).cloned() else { return };
        self.claim(port, &name, adjust, false);
        self.resolve();
    }

    /// Worth keeping: a setting that is not the default, and a unit at the default whose name has
    /// another setting too (without it, it would be taken for the other one next time).
    fn kept(&self, unit: &Unit) -> bool {
        self.units.iter().any(|u| u.name == unit.name && !u.adjust.is_default())
    }

    fn as_saved(&self, u: &Unit) -> SavedVelocity {
        SavedVelocity { name: u.name.clone(), port: u.port.clone().filter(|_| self.stable_ids), adjust: u.adjust }
    }

    /// What to keep for the next session.
    pub fn saved(&self) -> Vec<SavedVelocity> {
        self.units.iter().filter(|u| self.kept(u)).map(|u| self.as_saved(u)).collect()
    }

    /// The kept settings that no port present now has.
    pub fn unused(&self) -> Vec<(KeptId, SavedVelocity)> {
        self.units.iter().filter(|u| self.kept(u) && !u.here).map(|u| (u.id, self.as_saved(u))).collect()
    }

    /// Drop one of [`Self::unused`] (a device that is gone for good), and match again. One that
    /// has come into use since is left alone.
    pub fn forget(&mut self, id: KeptId) {
        if let Some(i) = self.units.iter().position(|u| u.id == id && !u.here) {
            let name = self.units.remove(i).name;
            // (said to be gone: what is left of its name may be told by the name again)
            if self.present.iter().filter(|(_, n)| *n == name).count() < 2 {
                self.several.remove(&name);
            }
            self.resolve();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const X2: f32 = 2.0;

    fn times(multiplier: f32) -> VelocityAdjust {
        VelocityAdjust::new(multiplier, None)
    }

    fn book(stable_ids: bool) -> VelocityBook {
        VelocityBook { stable_ids, ..VelocityBook::default() }
    }

    fn present(b: &mut VelocityBook, ports: &[(&str, &str)]) {
        b.set_present(&ports.iter().map(|(id, name)| ((*id).to_owned(), (*name).to_owned())).collect::<Vec<_>>());
    }

    /// The next session: only what was kept.
    fn restarted(b: &VelocityBook) -> VelocityBook {
        let mut next = book(b.stable_ids);
        next.load(b.saved());
        next
    }

    const A: (&str, &str) = ("24:0", "Keys:Keys MIDI 1 24:0");
    const B: (&str, &str) = ("28:0", "Keys:Keys MIDI 1 28:0");
    const C: (&str, &str) = ("32:0", "Keys:Keys MIDI 1 32:0");

    /// What is kept for a device: at a stable port, or (ALSA) one named as [`A`] is.
    fn kept(port: Option<&str>, multiplier: f32) -> SavedVelocity {
        SavedVelocity { name: if port.is_some() { "Keys" } else { "Keys:Keys MIDI 1" }.into(), port: port.map(Into::into), adjust: times(multiplier) }
    }

    /// Forget the kept setting that is not in use and reads as `saved`.
    fn forget(b: &mut VelocityBook, saved: &SavedVelocity) {
        let id = b.unused().iter().find(|(_, s)| s == saved).expect("not in use").0;
        b.forget(id);
    }

    fn unused(b: &VelocityBook) -> Vec<SavedVelocity> {
        b.unused().into_iter().map(|(_, s)| s).collect()
    }

    #[test]
    fn a_device_known_by_its_name_alone_does_not_overwrite_the_setting_it_was_given() {
        // review 6475447260 of PR #99: A was adjusted, B is here alone and gets A's setting
        let start = || {
            let mut b = book(false);
            b.load(vec![kept(None, X2)]);
            present(&mut b, &[B]);
            assert_eq!((b.get(B.0), b.in_doubt(B.0)), (times(X2), None));
            b
        };
        // Reset, or any other change, is B's; then A comes back, now or in the next session
        for changed in [1.0, 3.0] {
            let mut b = start();
            b.set(B.0, times(changed));
            assert_eq!((b.get(B.0), b.saved()), (times(changed), vec![kept(None, X2), kept(None, changed)]));
            assert_eq!(b.in_doubt(B.0).map(|(_, s)| s), Some(kept(None, X2)));
            let next = restarted(&b);
            for mut b in [b, next] {
                present(&mut b, &[A, B]);
                assert!(b.choices(A.0).contains(&times(X2)));
                b.choose(A.0, times(X2));
                assert_eq!(b.get(A.0), times(X2));
                assert_eq!(b.in_doubt(B.0), None, "A is here: no more doubt");
            }
        }
        // the user says it is the same device: one setting, the new one
        let mut b = start();
        b.set(B.0, times(3.0));
        b.set(B.0, times(4.0));
        let (id, _) = b.in_doubt(B.0).expect("one question, however often it changes");
        b.forget(id);
        assert_eq!((b.saved(), b.in_doubt(B.0), b.get(B.0)), (vec![kept(None, 4.0)], None, times(4.0)));
        b.set(B.0, times(1.0));
        assert!(b.saved().is_empty(), "known now: Reset leaves nothing behind");
        // or another one: both are kept
        let mut b = start();
        b.set(B.0, times(3.0));
        b.keep_both(B.0);
        assert_eq!((b.saved(), b.in_doubt(B.0)), (vec![kept(None, X2), kept(None, 3.0)], None));
        // or it is given the kept setting back: as before the change
        let mut b = start();
        b.set(B.0, times(3.0));
        b.set(B.0, times(X2));
        assert_eq!((b.saved(), b.in_doubt(B.0)), (vec![kept(None, X2)], None));
        b.set(B.0, times(1.0));
        assert_eq!(b.saved(), [kept(None, X2), kept(None, 1.0)], "still only assumed");
    }

    #[test]
    fn two_kept_units_are_two_however_equal_their_settings() {
        // review 6475447260 of PR #99: a third keyboard, alone, played at the setting of both
        let mut b = book(false);
        b.load(vec![kept(None, 4.0), kept(None, 4.0)]);
        present(&mut b, &[C]);
        assert_eq!((b.get(C.0), b.choices(C.0)), (times(1.0), vec![times(4.0), times(1.0)]));
        b.choose(C.0, times(1.0));
        assert_eq!(b.saved().len(), 3);
    }

    #[test]
    fn a_kept_setting_is_forgotten_only_while_it_is_not_in_use() {
        let mut b = book(false);
        b.load(vec![kept(None, X2)]);
        let (id, _) = b.unused()[0];
        present(&mut b, &[A]);
        b.forget(id);
        assert_eq!((b.saved(), b.get(A.0)), (vec![kept(None, X2)], times(X2)));
        // each device that comes to a port is told from the one before
        let first = b.arrival(A.0);
        present(&mut b, &[A]);
        assert_eq!(b.arrival(A.0), first);
        present(&mut b, &[(A.0, "Other 24:0")]);
        let other = b.arrival(A.0);
        present(&mut b, &[]);
        present(&mut b, &[(A.0, "Other 24:0")]);
        assert!(first.is_some() && first != other && other.is_some() && b.arrival(A.0) != other);
    }

    #[test]
    fn two_ports_of_one_name_have_their_own_settings() {
        for stable in [false, true] {
            let mut b = book(stable);
            present(&mut b, &[A, B]);
            b.set(A.0, times(X2));
            assert_eq!((b.get(A.0), b.get(B.0)), (times(X2), times(1.0)), "stable ids: {stable}");
            b.set(B.0, times(0.5));
            assert_eq!((b.get(A.0), b.get(B.0)), (times(X2), times(0.5)), "stable ids: {stable}");
            assert_eq!(b.saved().len(), 2);
        }
    }

    #[test]
    fn a_single_device_finds_its_setting_at_any_alsa_address() {
        let mut b = book(false);
        present(&mut b, &[A]);
        assert!(b.saved().is_empty(), "nothing to keep at the default");
        b.set(A.0, times(X2));
        present(&mut b, &[]);
        present(&mut b, &[("20:0", "Other 20:0"), B]);
        assert_eq!((b.get(B.0), b.get("20:0")), (times(X2), times(1.0)), "back at another address");
        // another device at the address it had does not get it
        present(&mut b, &[]);
        present(&mut b, &[(B.0, "Other 28:0")]);
        assert!(b.get(B.0).is_default());
        let mut next = restarted(&b);
        present(&mut next, &[A]);
        assert_eq!(next.get(A.0), times(X2));
        assert_eq!(b.saved()[0].port, None, "an ALSA address says nothing the next time");
    }

    #[test]
    fn an_alsa_port_that_could_be_either_of_two_units_waits_for_the_users_choice() {
        let mut b = book(false);
        present(&mut b, &[A, B]);
        b.set(A.0, times(X2));
        // next session, the ports in the other order for all we know: nothing is guessed
        let mut next = restarted(&b);
        present(&mut next, &[A, B]);
        assert_eq!((next.get(A.0), next.get(B.0)), (times(1.0), times(1.0)));
        assert_eq!(next.choices(A.0), [times(X2), times(1.0)]);
        assert_eq!(next.choices(B.0), [times(X2), times(1.0)]);
        assert_eq!(next.saved(), b.saved(), "nothing is lost while it waits");
        // with that one taken, the other port has the default, whichever unit it is
        next.choose(B.0, times(X2));
        assert_eq!((next.get(A.0), next.get(B.0)), (times(1.0), times(X2)));
        assert!(next.choices(A.0).is_empty() && next.choices(B.0).is_empty() && next.unused().is_empty());
        assert_eq!(next.saved().len(), 2, "no third unit was made up");
        // a second choice for a port that is known changes nothing
        next.choose(B.0, times(1.0));
        assert_eq!(next.get(B.0), times(X2));
        // one of them alone may be either, the one at the default included
        let mut alone = restarted(&next);
        present(&mut alone, &[A]);
        assert_eq!((alone.get(A.0), alone.choices(A.0)), (times(1.0), vec![times(X2), times(1.0)]));
        alone.choose(A.0, times(1.0));
        assert_eq!(unused(&alone).iter().map(|s| s.adjust).collect::<Vec<_>>(), [times(X2)], "the other's is kept");
        assert_eq!(alone.saved().len(), 2, "and no third unit was made up");
    }

    #[test]
    fn a_choice_for_one_alsa_port_does_not_decide_which_unit_another_is() {
        // review 6475065674 of PR #99: A at 2× is away, B at 1× and a new C are here
        let mut b = book(false);
        b.load([X2, 1.0].map(|m| kept(None, m)).into());
        present(&mut b, &[B, C]);
        b.choose(B.0, times(1.0));
        assert_eq!((b.get(C.0), b.choices(C.0)), (times(1.0), vec![times(X2), times(1.0)]), "C may be A or a new one");
        assert_eq!(unused(&b), [kept(None, X2)], "A's setting is not used up");
        b.choose(C.0, times(1.0));
        present(&mut b, &[B, C, A]);
        assert_eq!(b.choices(A.0), [times(X2), times(1.0)]);
        b.choose(A.0, times(X2));
        assert_eq!([A.0, B.0, C.0].map(|p| b.get(p)), [times(X2), times(1.0), times(1.0)]);
        // equal settings of the known units say nothing about a new one either
        let mut b = book(false);
        b.load([X2, X2].map(|m| kept(None, m)).into());
        present(&mut b, &[A, B]);
        b.choose(A.0, times(X2));
        assert_eq!((b.get(B.0), b.choices(B.0)), (times(1.0), vec![times(X2), times(1.0)]));
    }

    #[test]
    fn a_unit_known_by_its_name_alone_leaves_the_question_open_for_a_second_one() {
        // alone it gets the only setting kept for its name; the second one may be the real owner
        let mut b = book(false);
        b.load(vec![kept(None, X2)]);
        present(&mut b, &[A]);
        assert_eq!(b.get(A.0), times(X2));
        present(&mut b, &[A, B]);
        assert_eq!(b.get(A.0), times(X2), "what plays is not changed under the player");
        assert_eq!((b.get(B.0), b.choices(B.0)), (times(1.0), vec![times(X2), times(1.0)]));
        b.choose(B.0, times(X2));
        assert_eq!((b.get(A.0), b.get(B.0)), (times(X2), times(X2)));
        b.set(A.0, times(1.0));
        assert_eq!((b.get(A.0), b.get(B.0)), (times(1.0), times(X2)), "each its own");
        // a device that was adjusted here is not the second one: that needs no question
        let mut b = book(false);
        present(&mut b, &[A]);
        b.set(A.0, times(X2));
        present(&mut b, &[A, B]);
        assert!(b.choices(B.0).is_empty() && b.get(B.0).is_default());
    }

    #[test]
    fn once_two_ports_had_a_name_it_tells_neither_of_them() {
        let mut b = book(false);
        present(&mut b, &[A, B]);
        b.set(A.0, times(X2));
        b.set(B.0, times(0.5));
        present(&mut b, &[B]);
        assert_eq!(b.get(B.0), times(0.5), "the one that stays is known");
        present(&mut b, &[B, C]);
        assert_eq!((b.get(B.0), b.get(C.0), b.choices(C.0)), (times(0.5), times(1.0), vec![times(X2), times(1.0)]), "the first one back, or a third");
        // one kept setting, two ports without a unit, and one of them goes
        let mut b = book(false);
        b.load(vec![kept(None, X2)]);
        present(&mut b, &[A, B]);
        assert_eq!([A.0, B.0].map(|p| (b.get(p), b.choices(p).len())), [(times(1.0), 2); 2]);
        present(&mut b, &[B]);
        assert_eq!((b.get(B.0), b.choices(B.0).len()), (times(1.0), 2), "the one that went may have been its owner");
    }

    #[test]
    fn devices_at_the_default_need_no_choice_and_nothing_kept() {
        for stable in [false, true] {
            let mut b = book(stable);
            present(&mut b, &[A, B]);
            present(&mut b, &[B]);
            present(&mut b, &[C, B, A]);
            assert!([A.0, B.0, C.0].iter().all(|p| b.choices(p).is_empty()), "stable ids: {stable}");
            assert!(b.saved().is_empty() && b.unused().is_empty(), "stable ids: {stable}");
        }
        // nor is a socket it was once in, when it is adjusted at another
        let mut b = book(true);
        present(&mut b, &[("usb#x", "Keys")]);
        present(&mut b, &[("usb#y", "Keys")]);
        b.set("usb#y", times(X2));
        assert_eq!(b.saved(), [kept(Some("usb#y"), X2)]);
    }

    #[test]
    fn a_stable_port_id_names_the_unit_and_another_one_is_asked_about() {
        let (x, y, z) = (("usb#x", "Keys"), ("usb#y", "Keys"), ("usb#z", "Keys"));
        let mut b = book(true);
        present(&mut b, &[x, y]);
        b.set(x.0, times(X2));
        b.set(y.0, times(0.5));
        // whichever comes alone, and in any order, has its own
        let mut next = restarted(&b);
        present(&mut next, &[y]);
        assert_eq!(next.get(y.0), times(0.5));
        present(&mut next, &[y, x]);
        assert_eq!((next.get(x.0), next.get(y.0)), (times(X2), times(0.5)));
        // a third port while they are away: one of them in another socket, or a new unit
        let mut next = restarted(&b);
        present(&mut next, &[z]);
        assert_eq!((next.get(z.0), next.choices(z.0)), (times(1.0), vec![times(X2), times(0.5), times(1.0)]));
        next.choose(z.0, times(1.0));
        present(&mut next, &[z, x, y]);
        assert_eq!((next.get(x.0), next.get(y.0), next.get(z.0)), (times(X2), times(0.5), times(1.0)), "nothing taken over");
        let mut again = restarted(&next);
        present(&mut again, &[z]);
        assert!(again.choices(z.0).is_empty(), "asked once");
        // or one of them moved: its setting is found at the new socket from then on
        let mut moved = restarted(&b);
        present(&mut moved, &[z]);
        moved.choose(z.0, times(X2));
        let mut moved = restarted(&moved);
        present(&mut moved, &[z]);
        assert_eq!(moved.get(z.0), times(X2));
    }

    #[test]
    fn a_choice_for_one_stable_port_leaves_what_is_kept_for_the_others() {
        // review 6475065674 of PR #99: a and b both at 2×, b moved to c while a is away
        let mut b = book(true);
        b.load(["usb#a", "usb#b"].map(|p| kept(Some(p), X2)).into());
        present(&mut b, &[("usb#c", "Keys")]);
        assert_eq!(b.choices("usb#c"), [times(X2), times(1.0)]);
        b.choose("usb#c", times(X2));
        assert_eq!(b.saved(), ["usb#a", "usb#b", "usb#c"].map(|p| kept(Some(p), X2)));
        for mut b in [restarted(&b), b] {
            present(&mut b, &[("usb#c", "Keys"), ("usb#a", "Keys")]);
            assert_eq!([b.get("usb#a"), b.get("usb#c")], [times(X2); 2]);
            assert!(b.choices("usb#a").is_empty(), "a is where it was: nothing to ask");
            // the old socket's is dropped by the user, and only that one
            forget(&mut b, &kept(Some("usb#b"), X2));
            assert_eq!(b.saved().iter().filter_map(|s| s.port.as_deref()).collect::<Vec<_>>(), ["usb#a", "usb#c"]);
        }
        // so also while both are away: the one the user names, not its equal
        let mut b = book(true);
        b.load(["usb#a", "usb#b"].map(|p| kept(Some(p), X2)).into());
        forget(&mut b, &kept(Some("usb#b"), X2));
        assert_eq!(b.saved(), [kept(Some("usb#a"), X2)]);
        // the default too is kept for the port that has it
        let mut b = book(true);
        b.load(vec![kept(Some("usb#a"), X2), kept(Some("usb#b"), 1.0)]);
        present(&mut b, &[("usb#c", "Keys")]);
        b.choose("usb#c", times(1.0));
        present(&mut b, &[("usb#c", "Keys"), ("usb#b", "Keys")]);
        assert!(b.choices("usb#b").is_empty());
    }

    #[test]
    fn one_kept_setting_is_not_given_to_a_stable_port_that_is_another() {
        let mut b = book(true);
        b.load(vec![kept(Some("usb#x"), X2)]);
        present(&mut b, &[("usb#y", "Keys")]);
        assert_eq!((b.get("usb#y"), b.choices("usb#y")), (times(1.0), vec![times(X2), times(1.0)]));
    }

    #[test]
    fn another_device_at_the_address_of_one_unplugged_between_two_scans_does_not_get_its_setting() {
        let mut b = book(false);
        present(&mut b, &[A]);
        b.set(A.0, times(X2));
        b.cell(A.0).adjust(40.0 / 127.0);
        present(&mut b, &[(A.0, "Other 24:0")]);
        assert_eq!((b.get(A.0), b.last(A.0)), (times(1.0), None), "nor its monitor");
        present(&mut b, &[(A.0, "Other 24:0"), B]);
        assert_eq!((b.get(A.0), b.get(B.0)), (times(1.0), times(X2)));
    }

    #[test]
    fn forgetting_a_device_that_is_gone_ends_the_question() {
        let mut b = book(false);
        present(&mut b, &[A, B]);
        b.set(A.0, times(X2));
        b.set(B.0, times(0.5));
        let mut next = restarted(&b);
        present(&mut next, &[A]);
        assert_eq!(next.unused().len(), 2);
        forget(&mut next, &kept(None, 0.5));
        assert_eq!(next.get(A.0), times(X2), "only one is left it can be");
        assert!(next.unused().is_empty());
        assert_eq!(next.saved().len(), 1);
        // the same in the session that had both
        present(&mut b, &[]);
        present(&mut b, &[C]);
        assert_eq!(b.choices(C.0).len(), 3);
        forget(&mut b, &kept(None, 0.5));
        assert_eq!((b.get(C.0), b.choices(C.0).len()), (times(X2), 0));
    }

    #[test]
    fn a_port_opened_before_a_scan_saw_it_has_its_setting() {
        let mut b = book(false);
        b.load(vec![SavedVelocity { name: "Keys:Keys MIDI 1".into(), port: None, adjust: times(X2) }]);
        b.arrived(A.0, A.1);
        assert_eq!(b.cell(A.0).get(), times(X2));
        // replaced since that scan
        b.arrived(A.0, "Other 24:0");
        assert!(b.cell(A.0).get().is_default());
    }
}
