//! What midir does not tell about its connection to an ALSA port: whether the subscription it
//! made is still there. The sequencer lists the subscribers of each port. It ends a subscription
//! with either of its ports, and no later port at the same address gets it back.

use alsa::seq::{Addr, PortSubscribeIter, QuerySubsType, Seq};

/// Whether the port `id` (`client:port`, midir's id) sends to a port named `input` now.
pub(crate) fn sends_to(id: &str, input: &str) -> Result<bool, String> {
    let address: Addr = id.parse().map_err(|e| format!("{id}: {e}"))?;
    let seq = Seq::open(None, None, true).map_err(|e| e.to_string())?;
    let sends = PortSubscribeIter::new(&seq, address, QuerySubsType::READ).any(|s| seq.get_any_port_info(s.get_dest()).is_ok_and(|p| p.get_name() == Ok(input)));
    Ok(sends)
}

/// Another program's MIDI output, for the tests that need a real sequencer.
#[cfg(test)]
pub(crate) mod test_source {
    use alsa::seq::{EvNote, Event, EventType, PortCap, PortType, Seq};
    use std::ffi::CString;

    pub struct Source {
        seq: Seq,
        port: i32,
    }

    impl Source {
        pub fn new(name: &str) -> Self {
            let seq = Seq::open(None, None, true).expect("the ALSA sequencer");
            seq.set_client_name(&CString::new(name).unwrap()).unwrap();
            let port = seq.create_simple_port(c"MIDI 1", PortCap::READ | PortCap::SUBS_READ, PortType::MIDI_GENERIC | PortType::APPLICATION).unwrap();
            Self { seq, port }
        }

        /// One at the address `id`, which is free: the sequencer gives out the lowest number.
        pub fn at(id: &str, name: &str) -> Self {
            let mut others = Vec::new();
            for _ in 0..32 {
                let source = Self::new(name);
                if source.id() == id {
                    return source;
                }
                others.push(source); // keeps its number from being given out again
            }
            panic!("no client got the address {id}");
        }

        pub fn id(&self) -> String {
            format!("{}:{}", self.seq.client_id().unwrap(), self.port)
        }

        pub fn note_on(&self, note: u8, velocity: u8) {
            let mut e = Event::new(EventType::Noteon, &EvNote { channel: 0, note, velocity, off_velocity: 0, duration: 0 });
            e.set_source(self.port);
            e.set_subs();
            e.set_direct();
            self.seq.event_output_direct(&mut e).expect("sent");
        }
    }
}
