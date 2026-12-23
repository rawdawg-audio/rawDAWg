//! Which velocity setting belongs to which MIDI input port (ADR 0023).
//!
//! Every port has its own live setting and monitor. What is kept across restarts and
//! reconnections belongs to a **unit**, one physical device: a port that appears gets the
//! setting of a known unit only when no other unit could be meant. Otherwise it plays
//! unadjusted until the user says which unit it is ([`VelocityBook::choose`]).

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

/// One physical device, as far as it can be told from others.
struct Unit {
    name: String,
    port: Option<String>,
    adjust: VelocityAdjust,
    /// It is the device at `port` now.
    here: bool,
}

pub(crate) struct VelocityBook {
    /// Whether a port id names the same unit in every session (the device interface path on
    /// Windows), rather than an address given in the order devices are plugged in (ALSA).
    stable_ids: bool,
    units: Vec<Unit>,
    /// The live setting and monitor of each port, by port id.
    cells: HashMap<String, Arc<VelocityCell>>,
    /// The ports present now: (id, device name).
    present: Vec<(String, String)>,
}

impl Default for VelocityBook {
    fn default() -> Self {
        Self { stable_ids: !cfg!(target_os = "linux"), units: Vec::new(), cells: HashMap::new(), present: Vec::new() }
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

    fn unit_mut(&mut self, port: &str) -> Option<&mut Unit> {
        self.units.iter_mut().find(|u| u.here && u.port.as_deref() == Some(port))
    }

    /// The live setting of a port, shared with its device thread.
    pub fn cell(&mut self, port: &str) -> &Arc<VelocityCell> {
        self.cells.entry(port.to_owned()).or_default()
    }

    /// The settings kept from the last session, in place of everything known so far.
    pub fn load(&mut self, saved: Vec<SavedVelocity>) {
        self.units = saved.into_iter().map(|s| Unit { name: s.name, port: s.port, adjust: s.adjust, here: false }).collect();
        self.resolve();
    }

    /// The ports present now, as (id, port name). Called before a port that came back is opened,
    /// so its first note already has the setting it should.
    pub fn set_present(&mut self, ports: &[(String, String)]) {
        self.present = ports.iter().map(|(id, name)| (id.clone(), self.device_name(name))).collect();
        let present = &self.present;
        self.cells.retain(|id, _| present.iter().any(|(p, _)| p == id));
        for u in &mut self.units {
            u.here &= present.iter().any(|(id, name)| u.port.as_ref() == Some(id) && u.name == *name);
        }
        self.resolve();
    }

    /// A port that is about to be opened, which the last scan may not have seen.
    pub fn arrived(&mut self, id: &str, port_name: &str) {
        if !self.present.iter().any(|(p, _)| p == id) {
            self.present.push((id.to_owned(), self.device_name(port_name)));
            self.resolve();
        }
    }

    /// Match the ports that have no unit with the units that are not here.
    fn resolve(&mut self) {
        if self.stable_ids {
            for (id, name) in &self.present {
                if !self.units.iter().any(|u| u.here && u.port.as_ref() == Some(id))
                    && let Some(u) = self.units.iter_mut().find(|u| !u.here && u.port.as_ref() == Some(id) && u.name == *name)
                {
                    u.here = true;
                }
            }
        }
        let open: Vec<(String, String)> = self.present.iter().filter(|(id, _)| self.unit(id).is_none()).cloned().collect();
        for name in open.iter().map(|(_, name)| name).collect::<BTreeSet<_>>() {
            let ports: Vec<&String> = open.iter().filter(|(_, n)| n == name).map(|(id, _)| id).collect();
            let free: Vec<usize> = (0..self.units.len()).filter(|&i| !self.units[i].here && self.units[i].name == *name).collect();
            // a unit not known yet: certainly possible with more ports than units, and where a
            // port id names the unit, one that no unit has
            let may_be_new = self.stable_ids || ports.len() > free.len();
            let mut settings = free.iter().map(|&i| self.units[i].adjust).chain(may_be_new.then(VelocityAdjust::default));
            let first = settings.next();
            // several settings could be meant: the user says which (`choose`)
            if settings.any(|s| Some(s) != first) {
                continue;
            }
            for (k, port) in ports.into_iter().enumerate() {
                match free.get(k) {
                    Some(&i) => (self.units[i].port, self.units[i].here) = (Some(port.clone()), true),
                    None => self.units.push(Unit { name: name.clone(), port: Some(port.clone()), adjust: VelocityAdjust::default(), here: true }),
                }
            }
        }
        for i in 0..self.present.len() {
            let id = self.present[i].0.clone();
            let adjust = self.unit(&id).map(|u| u.adjust).unwrap_or_default();
            self.cell(&id).set(adjust);
        }
    }

    pub fn set(&mut self, port: &str, adjust: VelocityAdjust) {
        if let Some(u) = self.unit_mut(port) {
            u.adjust = adjust;
        } else if let Some((_, name)) = self.present.iter().find(|(id, _)| id == port) {
            self.units.push(Unit { name: name.clone(), port: Some(port.to_owned()), adjust, here: true });
            self.resolve();
        }
        if let Some(cell) = self.cells.get(port) {
            cell.set(adjust);
        }
    }

    pub fn get(&self, port: &str) -> VelocityAdjust {
        self.cells.get(port).map(|c| c.get()).unwrap_or_default()
    }

    pub fn last(&self, port: &str) -> Option<(u8, u8)> {
        self.cells.get(port)?.last()
    }

    /// The settings that could be this port's, when that cannot be told: those of the units of
    /// its name that are not here, and the default (another unit). Empty once it is known.
    pub fn choices(&self, port: &str) -> Vec<VelocityAdjust> {
        let Some((_, name)) = self.present.iter().find(|(id, _)| id == port) else { return Vec::new() };
        if self.unit(port).is_some() {
            return Vec::new();
        }
        let mut out: Vec<VelocityAdjust> = Vec::new();
        for u in self.units.iter().filter(|u| !u.here && u.name == *name && !u.adjust.is_default()) {
            if !out.contains(&u.adjust) {
                out.push(u.adjust);
            }
        }
        out.push(VelocityAdjust::default());
        out
    }

    /// The user's answer to [`Self::choices`]: this port is the unit with that setting (a unit
    /// not known yet, when none has it). The other ports are matched again with what is left.
    pub fn choose(&mut self, port: &str, adjust: VelocityAdjust) {
        if self.unit(port).is_some() {
            return;
        }
        let Some((_, name)) = self.present.iter().find(|(id, _)| id == port).cloned() else { return };
        match self.units.iter_mut().find(|u| !u.here && u.name == name && u.adjust == adjust) {
            Some(u) => (u.port, u.here) = (Some(port.to_owned()), true),
            None => self.units.push(Unit { name, port: Some(port.to_owned()), adjust, here: true }),
        }
        self.resolve();
    }

    /// Worth keeping: a setting that is not the default, and every unit that shares its name with
    /// another one (at the default too, or it would be taken for the other next time).
    fn kept(&self, unit: &Unit) -> bool {
        !unit.adjust.is_default() || self.units.iter().filter(|u| u.name == unit.name).count() > 1
    }

    fn saved_where(&self, which: impl Fn(&Unit) -> bool) -> Vec<SavedVelocity> {
        let port = |u: &Unit| u.port.clone().filter(|_| self.stable_ids);
        self.units.iter().filter(|u| self.kept(u) && which(u)).map(|u| SavedVelocity { name: u.name.clone(), port: port(u), adjust: u.adjust }).collect()
    }

    /// What to keep for the next session.
    pub fn saved(&self) -> Vec<SavedVelocity> {
        self.saved_where(|_| true)
    }

    /// The kept settings that no port present now has.
    pub fn unused(&self) -> Vec<SavedVelocity> {
        self.saved_where(|u| !u.here)
    }

    /// Drop one of [`Self::unused`] (a device that is gone for good), and match again.
    pub fn forget(&mut self, saved: &SavedVelocity) {
        let stable = self.stable_ids;
        if let Some(i) = self.units.iter().position(|u| !u.here && u.name == saved.name && u.adjust == saved.adjust && (!stable || u.port == saved.port)) {
            self.units.remove(i);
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
        // the one answer settles both
        next.choose(B.0, times(X2));
        assert_eq!((next.get(A.0), next.get(B.0)), (times(1.0), times(X2)));
        assert!(next.choices(A.0).is_empty() && next.choices(B.0).is_empty() && next.unused().is_empty());
        // a second choice for a port that is known changes nothing
        next.choose(B.0, times(1.0));
        assert_eq!(next.get(B.0), times(X2));
        // one of them alone may be either, the one at the default included
        let mut alone = restarted(&next);
        present(&mut alone, &[A]);
        assert_eq!((alone.get(A.0), alone.choices(A.0)), (times(1.0), vec![times(X2), times(1.0)]));
        alone.choose(A.0, times(1.0));
        assert_eq!(alone.unused().iter().map(|s| s.adjust).collect::<Vec<_>>(), [times(X2)], "the other's is kept");
        assert_eq!(alone.saved().len(), 2, "and no third unit was made up");
    }

    #[test]
    fn a_unit_unplugged_while_its_twin_stays_is_known_again() {
        let mut b = book(false);
        present(&mut b, &[A, B]);
        b.set(A.0, times(X2));
        b.set(B.0, times(0.5));
        present(&mut b, &[B]);
        assert_eq!(b.get(B.0), times(0.5));
        present(&mut b, &[B, ("32:0", "Keys:Keys MIDI 1 32:0")]);
        assert_eq!((b.get(B.0), b.get("32:0")), (times(0.5), times(X2)));
        // both unplugged: either may be the one that comes back
        present(&mut b, &[]);
        present(&mut b, &[A]);
        assert_eq!((b.get(A.0), b.choices(A.0).len()), (times(1.0), 3));
    }

    #[test]
    fn units_with_equal_settings_need_no_choice() {
        let mut b = book(false);
        present(&mut b, &[A, B]);
        b.set(A.0, times(X2));
        b.set(B.0, times(X2));
        let mut next = restarted(&b);
        present(&mut next, &[A, B]);
        assert_eq!((next.get(A.0), next.get(B.0)), (times(X2), times(X2)));
        // and each is its own from there
        next.set(A.0, times(3.0));
        assert_eq!(next.get(B.0), times(X2));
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
        // or the same unit, moved: its setting is found at the new socket from then on
        let mut moved = restarted(&b);
        present(&mut moved, &[z]);
        moved.choose(z.0, times(X2));
        let mut moved = restarted(&moved);
        present(&mut moved, &[z]);
        assert_eq!(moved.get(z.0), times(X2));
    }

    #[test]
    fn one_kept_setting_is_not_given_to_what_may_be_another_unit() {
        let one = |stable, port: &str| {
            let mut b = book(stable);
            b.load(vec![SavedVelocity { name: if stable { "Keys" } else { "Keys:Keys MIDI 1" }.into(), port: stable.then(|| port.into()), adjust: times(X2) }]);
            b
        };
        // two ALSA ports, one of them new: which one cannot be told
        let mut b = one(false, "");
        present(&mut b, &[A, B]);
        assert_eq!([A.0, B.0].map(|p| (b.get(p), b.choices(p).len())), [(times(1.0), 2); 2]);
        b.choose(A.0, times(1.0));
        assert_eq!((b.get(A.0), b.get(B.0)), (times(1.0), times(X2)), "it is the other one's");
        // a port id that names another unit, or this one in another socket
        let mut b = one(true, "usb#x");
        present(&mut b, &[("usb#y", "Keys")]);
        assert_eq!((b.get("usb#y"), b.choices("usb#y")), (times(1.0), vec![times(X2), times(1.0)]));
    }

    #[test]
    fn another_device_at_the_address_of_one_unplugged_between_two_scans_does_not_get_its_setting() {
        let mut b = book(false);
        present(&mut b, &[A]);
        b.set(A.0, times(X2));
        present(&mut b, &[(A.0, "Other 24:0")]);
        assert!(b.get(A.0).is_default());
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
        let sold = next.unused().into_iter().find(|s| s.adjust == times(0.5)).unwrap();
        next.forget(&sold);
        assert_eq!(next.get(A.0), times(X2), "only one is left it can be");
        assert!(next.unused().is_empty());
        assert_eq!(next.saved().len(), 1);
    }

    #[test]
    fn a_port_opened_before_a_scan_saw_it_has_its_setting() {
        let mut b = book(false);
        b.load(vec![SavedVelocity { name: "Keys:Keys MIDI 1".into(), port: None, adjust: times(X2) }]);
        b.arrived(A.0, A.1);
        assert_eq!(b.cell(A.0).get(), times(X2));
    }
}
