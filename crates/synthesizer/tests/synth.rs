//! T-VOICE / T-OSC / T-RT checks for `native.synth`.

use rawdawg_dsp::analysis::{dominant_frequency, features};
use rawdawg_dsp::math::{peak, rms};
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_synthesizer::params;
use rawdawg_synthesizer::patch::{Generator, Layer, Patch, VoiceMode};
use rawdawg_synthesizer::{Synth, TYPE_ID};
use rawdawg_types::ParamId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: f64 = 48_000.0;

struct Harness {
    synth: Synth,
    l: Vec<f32>,
    r: Vec<f32>,
    transport: TransportView<'static>,
}

impl Harness {
    fn new(patch: Patch, sr: f64, max_frames: usize) -> Self {
        let mut synth = Synth::new(patch);
        synth.prepare(&PrepareSpec::new(sr, max_frames, BusLayout::Stereo)).unwrap();
        Self { synth, l: vec![0.0; max_frames], r: vec![0.0; max_frames], transport: TransportView::stopped(sr) }
    }

    /// Process one block; returns (left, right) copies.
    fn block(&mut self, frames: usize, events: &[TimedEvent]) -> (Vec<f32>, Vec<f32>) {
        let mut outs: [&mut [f32]; 2] = [&mut self.l[..frames], &mut self.r[..frames]];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(frames, &mut outs), events, transport: &self.transport };
        self.synth.process(&mut ctx);
        (self.l[..frames].to_vec(), self.r[..frames].to_vec())
    }

    /// Render `total` frames in blocks of `block`, applying events at absolute frames.
    fn render(&mut self, total: usize, block: usize, events: &[(usize, TimedEvent)]) -> Vec<f32> {
        let mut out = Vec::with_capacity(total);
        let mut pos = 0;
        let mut evbuf: Vec<TimedEvent> = Vec::new();
        while pos < total {
            let n = block.min(total - pos);
            evbuf.clear();
            for (at, ev) in events {
                if *at >= pos && *at < pos + n {
                    let mut e = *ev;
                    e.frame = (*at - pos) as u32;
                    evbuf.push(e);
                }
            }
            rawdawg_types::events::sort_events(&mut evbuf);
            let (l, _) = self.block(n, &evbuf);
            out.extend_from_slice(&l);
            pos += n;
        }
        out
    }
}

fn on(id: u32, pitch: u8, vel: f32) -> TimedEvent {
    TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, id, pitch, vel)
}
fn off(id: u32, pitch: u8) -> TimedEvent {
    TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, id, pitch)
}

fn sine_patch() -> Patch {
    Patch { layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..Patch::default() }
}

#[test]
fn type_id_and_descriptors() {
    let s = Synth::default();
    assert_eq!(s.type_id(), TYPE_ID);
    assert_eq!(s.type_id(), "native.synth");
    assert!(s.descriptors().len() > 20);
}

#[test]
fn a4_renders_440hz_within_half_hz_at_all_rates() {
    for sr in [44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0] {
        for patch in [Patch::default(), sine_patch()] {
            let mut h = Harness::new(patch, sr, 512);
            let total = (2.0 * sr) as usize;
            let buf = h.render(total, 512, &[(0, on(1, 69, 1.0))]);
            // skip attack
            let f = dominant_frequency(&buf[(sr as usize) / 10..], sr);
            assert!((f - 440.0).abs() < 0.5, "sr={sr}: {f}");
        }
    }
}

#[test]
fn default_patch_is_audible_at_moderate_level_and_silent_before_notes() {
    let mut h = Harness::new(Patch::default(), SR, 256);
    let silent = h.render(4800, 256, &[]);
    assert!(peak(&silent) == 0.0);
    let buf = h.render(48_000, 256, &[(0, on(1, 60, 0.8))]);
    let p = peak(&buf[2400..]);
    assert!(p > 0.05 && p < 0.7, "peak {p}");
    assert!(buf.iter().all(|s| s.is_finite()));
}

#[test]
fn release_leads_to_silence_with_no_hanging_notes() {
    let mut h = Harness::new(Patch::default(), SR, 256);
    // chord on, off at 0.5 s, render 1.5 s
    let evs = vec![(0, on(1, 60, 1.0)), (0, on(2, 64, 1.0)), (0, on(3, 67, 1.0)), (24_000, off(1, 60)), (24_000, off(2, 64)), (24_000, off(3, 67))];
    let buf = h.render(72_000, 256, &evs);
    assert!(rms(&buf[12_000..24_000]) > 0.02);
    // release 180 ms → by 0.5 s + 0.25 s everything must be silent
    assert_eq!(peak(&buf[36_000..]), 0.0, "sound persisted after release");
    assert_eq!(h.synth.stats().active_voices, 0);
}

#[test]
fn polyphony_sums_and_voice_count_tracks_notes() {
    let mut h = Harness::new(sine_patch(), SR, 256);
    let evs: Vec<(usize, TimedEvent)> = (0..8).map(|i| (0, on(i, 48 + i as u8 * 3, 0.9))).collect();
    let buf = h.render(9600, 256, &evs);
    assert_eq!(h.synth.stats().active_voices, 8);
    let one = Harness::new(sine_patch(), SR, 256).render(9600, 256, &[(0, on(0, 48, 0.9))]);
    assert!(rms(&buf[4800..]) > rms(&one[4800..]) * 1.5);
}

#[test]
fn voice_stealing_is_bounded_and_click_free() {
    let mut p = sine_patch();
    p.max_voices = 4;
    let mut h = Harness::new(p, SR, 64);
    let evs: Vec<(usize, TimedEvent)> = (0..12).map(|i| (i * 64, on(i as u32, 40 + i as u8, 0.9))).collect();
    let buf = h.render(64 * 40, 64, &evs);
    let st = h.synth.stats();
    assert!(st.active_voices <= 4 + rawdawg_synthesizer::synth::SPARE_VOICES as u32);
    assert!(st.stolen_voices >= 8, "stolen {}", st.stolen_voices);
    // after fades complete only 4 logical voices remain
    h.render(4800, 64, &[]);
    assert_eq!(h.synth.stats().active_voices, 4);
    // no hard discontinuities: max sample-to-sample jump bounded (voices are soft sines ~0.3 peak)
    let max_jump = buf.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(max_jump < 0.15, "click detected: jump {max_jump}");
}

#[test]
fn sustain_pedal_is_one_per_midi_channel_whoever_presses_it() {
    // ADR 0012 (owner decision on review 6164523843): one pedal per MIDI channel, as a MIDI
    // instrument has; the last input to press or lift it decides. Held by the typing keyboard's
    // pedal, a note is released by a MIDI device's pedal-up on its channel, not by one on
    // another channel
    let mut h = Harness::new(sine_patch(), SR, 256);
    let pedal = |src, ch, value| TimedEvent::new(0, src, ch, EventKind::Control { cc: 64, value });
    let evs = vec![
        (0, pedal(EventSource::TypingKeyboard, 0, 1.0)),
        (0, on(1, 60, 1.0)),
        (4800, off(1, 60)),
        (9600, pedal(EventSource::MidiDevice(0), 1, 0.0)),
        (24_000, pedal(EventSource::MidiDevice(0), 0, 0.0)),
    ];
    let buf = h.render(48_000, 256, &evs);
    // held by the pedal between 0.1 s and 0.5 s (another channel's pedal-up must not release it)
    assert!(rms(&buf[12_000..24_000]) > 0.02);
    // released after any input's pedal-up on its channel (180 ms release)
    assert_eq!(peak(&buf[40_000..]), 0.0);
    // and the pedal is up: the typing keyboard's next note ends at its key
    let buf = h.render(48_000, 256, &[(0, on(2, 64, 1.0)), (2_400, off(2, 64))]);
    assert_eq!(peak(&buf[24_000..]), 0.0, "the pedal stayed down for the input that pressed it");
    // and a pedal pressed by one input holds another input's notes on that channel
    let mut h = Harness::new(sine_patch(), SR, 256);
    let midi_on = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 7, 72, 1.0);
    let midi_off = TimedEvent::note_off(0, EventSource::MidiDevice(0), 0, 7, 72);
    let buf = h.render(48_000, 256, &[(0, pedal(EventSource::TypingKeyboard, 0, 1.0)), (0, midi_on), (4800, midi_off)]);
    assert!(rms(&buf[24_000..]) > 0.02, "the typing keyboard's pedal holds the device's note");
}

#[test]
fn note_off_from_other_source_does_not_release() {
    let mut h = Harness::new(sine_patch(), SR, 256);
    let foreign_off = TimedEvent::note_off(0, EventSource::MidiDevice(3), 0, 1, 60);
    let buf = h.render(24_000, 256, &[(0, on(1, 60, 1.0)), (2400, foreign_off)]);
    assert!(rms(&buf[12_000..]) > 0.02, "note was released by a foreign source");
    assert_eq!(h.synth.stats().active_voices, 1);
}

#[test]
fn all_notes_off_for_source_only_affects_that_source() {
    let mut h = Harness::new(sine_patch(), SR, 256);
    let midi_on = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 7, 72, 1.0);
    let typing_panic = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: Some(EventSource::TypingKeyboard) });
    h.render(2400, 256, &[(0, on(1, 60, 1.0)), (0, midi_on), (1000, typing_panic)]);
    h.render(24_000, 256, &[]);
    assert_eq!(h.synth.stats().active_voices, 1);
    let global = TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None });
    h.render(24_000, 256, &[(0, global)]);
    assert_eq!(h.synth.stats().active_voices, 0);
}

#[test]
fn mono_legato_glides_and_returns_to_held_note() {
    let mut p = sine_patch();
    p.voice_mode = VoiceMode::MonoLegato;
    p.portamento_s = 0.05;
    let mut h = Harness::new(p, SR, 256);
    let evs = vec![(0, on(1, 60, 1.0)), (24_000, on(2, 72, 1.0)), (48_000, off(2, 72)), (72_000, off(1, 60))];
    let buf = h.render(96_000, 256, &evs);
    assert_eq!(h.synth.stats().active_voices, 0);
    let f1 = dominant_frequency(&buf[12_000..24_000], SR);
    let f2 = dominant_frequency(&buf[36_000..48_000], SR);
    let f3 = dominant_frequency(&buf[60_000..72_000], SR);
    assert!((f1 - 261.63).abs() < 1.0, "{f1}");
    assert!((f2 - 523.25).abs() < 1.0, "{f2}");
    assert!((f3 - 261.63).abs() < 1.0, "returned to held note: {f3}");
    // glide: frequency measured right after the second note-on lies between
    let glide = dominant_frequency(&buf[24_000..24_000 + 1024], SR);
    assert!(glide > 270.0 && glide < 520.0, "glide {glide}");
    // envelope never retriggered: no silence gap around the transition
    assert!(rms(&buf[24_000..25_000]) > 0.05);
}

#[test]
fn pitch_bend_moves_pitch_by_range() {
    let mut h = Harness::new(sine_patch(), SR, 256);
    let bend = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::PitchBend { value: 1.0 });
    let buf = h.render(48_000, 256, &[(0, on(1, 69, 1.0)), (24_000, bend)]);
    let f_before = dominant_frequency(&buf[8000..24_000], SR);
    let f_after = dominant_frequency(&buf[28_000..48_000], SR);
    assert!((f_before - 440.0).abs() < 0.5);
    // +2 semitones = 493.88 Hz
    assert!((f_after - 493.88).abs() < 1.0, "{f_after}");
}

#[test]
fn block_partition_invariance() {
    let evs = vec![(0, on(1, 60, 0.9)), (777, on(2, 67, 0.7)), (5000, off(1, 60)), (9001, off(2, 67))];
    let reference = Harness::new(Patch::default(), SR, 2048).render(24_000, 2048, &evs);
    for block in [32usize, 64, 127, 128, 256, 511, 1024] {
        let other = Harness::new(Patch::default(), SR, 2048).render(24_000, block, &evs);
        let max_err = reference.iter().zip(&other).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_err <= 1e-5, "block {block}: max error {max_err}");
    }
}

#[test]
fn repeated_render_is_deterministic() {
    let evs = vec![(0, on(1, 60, 0.9)), (100, on(2, 64, 0.5))];
    let a = Harness::new(Patch::default(), SR, 256).render(12_000, 256, &evs);
    let b = Harness::new(Patch::default(), SR, 256).render(12_000, 256, &evs);
    assert_eq!(a, b);
}

#[test]
fn parameters_round_trip_and_change_sound() {
    let mut h = Harness::new(Patch::default(), SR, 256);
    let cutoff = ParamId(params::FILTER_CUTOFF);
    let d = h.synth.descriptors().iter().find(|d| d.id == cutoff).unwrap();
    assert!(h.synth.set_param(cutoff, d.to_normalized(300.0)));
    assert!((d.to_physical(h.synth.param(cutoff).unwrap()) - 300.0).abs() < 0.5);
    let dark = h.render(24_000, 256, &[(0, on(1, 48, 1.0))]);
    let mut h2 = Harness::new(Patch::default(), SR, 256);
    let bright = h2.render(24_000, 256, &[(0, on(1, 48, 1.0))]);
    let (_, c_dark, _) = features(&dark[4800..], SR);
    let (_, c_bright, _) = features(&bright[4800..], SR);
    assert!(c_dark < c_bright * 0.5, "centroid dark {c_dark} bright {c_bright}");
    // every descriptor round-trips its default
    for d in h.synth.descriptors() {
        if let Some(n) = h.synth.param(d.id) {
            assert!((0.0..=1.0).contains(&n), "{}", d.key);
        }
    }
    assert!(!h.synth.set_param(ParamId(99_999), 0.5));
    assert!(!h.synth.set_param(cutoff, f32::NAN));
}

#[test]
fn param_event_in_block_applies_at_offset() {
    let mut h = Harness::new(sine_patch(), SR, 256);
    let gain_desc = h.synth.descriptors().iter().find(|d| d.id.0 == params::MASTER_GAIN).unwrap();
    let mute = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(params::MASTER_GAIN), value: gain_desc.to_normalized(-60.0) });
    let buf = h.render(24_000, 256, &[(0, on(1, 60, 1.0)), (12_000, mute)]);
    assert!(rms(&buf[6000..12_000]) > 0.02);
    assert!(rms(&buf[18_000..]) < 0.002);
}

#[test]
fn state_save_load_round_trip_and_rejects_garbage() {
    let mut s = Synth::default();
    s.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    s.set_param(ParamId(params::AMP_RELEASE), 0.9);
    let bytes = s.save_state();
    let mut t = Synth::default();
    t.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    t.load_state(&bytes).unwrap();
    assert_eq!(s.patch(), t.patch());
    assert!(t.load_state(b"{\"version\": 5}").is_err());
    assert_eq!(s.patch(), t.patch(), "failed load must not alter state");
    let mut bad = Patch::default();
    bad.layers[0].generator = Generator::Basic { wave: rawdawg_dsp::oscillator::BasicWave::Saw, pulse_width: 3.0 };
    assert!(t.load_state(&bad.to_json()).is_err());
}

#[test]
fn process_path_is_allocation_free() {
    let mut p = Patch::default();
    p.layers.push(Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw));
    p.layers.push(Layer::basic(rawdawg_dsp::oscillator::BasicWave::Pulse));
    p.max_voices = 16;
    let mut h = Harness::new(p, SR, 2048);
    // warm up
    h.render(4096, 256, &[(0, on(1, 60, 1.0))]);
    let pedal = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 64, value: 1.0 });
    let bend = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::PitchBend { value: 0.3 });
    let param = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(params::FILTER_CUTOFF), value: 0.4 });
    let transpose = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(params::layer_param(1, params::L_TRANSPOSE)), value: 0.8 });
    let mut events: Vec<TimedEvent> = Vec::new();
    for i in 0..40u32 {
        events.push(on(100 + i, 36 + (i % 40) as u8, 0.8));
    }
    events.push(pedal);
    events.push(bend);
    events.push(param);
    events.push(transpose);
    for i in 0..10u32 {
        events.push(off(100 + i, 36 + i as u8));
    }
    events.push(TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }));
    let mut frames_list = [32usize, 64, 127, 256, 511, 1024, 2048].iter().cycle();
    let (_, allocs) = measure_rt(|| {
        for _ in 0..64 {
            let n = *frames_list.next().unwrap();
            for ev in events.iter_mut() {
                ev.frame = 0;
            }
            rawdawg_types::events::sort_events(&mut events);
            let mut outs: [&mut [f32]; 2] = [&mut h.l[..n], &mut h.r[..n]];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &events, transport: &h.transport };
            h.synth.process(&mut ctx);
            h.synth.reset();
        }
    });
    assert_eq!(allocs, 0, "allocations observed on the process path");
}

#[test]
fn multi_layer_patch_mixes_layers_with_pan() {
    let mut p = sine_patch();
    let mut right = Layer::basic(rawdawg_dsp::oscillator::BasicWave::Triangle);
    right.pan = 1.0;
    right.coarse_semitones = 12;
    p.layers[0].pan = -1.0;
    p.layers.push(right);
    let mut h = Harness::new(p, SR, 8192);
    h.render(2400, 256, &[(0, on(1, 57, 1.0))]);
    let (l, r) = h.block(8192, &[]);
    let fl = dominant_frequency(&l, SR);
    let fr = dominant_frequency(&r, SR);
    assert!((fl - 220.0).abs() < 1.0, "{fl}");
    assert!((fr - 440.0).abs() < 1.0, "{fr}");
}

#[test]
fn live_table_update_changes_sound_without_retrigger_and_retires_old_table() {
    use rawdawg_dsp::wavetable::{TableBuilder, cycles};
    use rawdawg_synthesizer::table_channel;
    let (mut sender, inbox) = table_channel();
    let mut synth = Synth::new(Patch::default());
    synth.set_table_inbox(inbox);
    synth.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let mut h = Harness { synth, l: vec![0.0; 256], r: vec![0.0; 256], transport: TransportView::stopped(SR) };
    let before = h.render(24_000, 256, &[(0, on(1, 48, 1.0))]);
    let (_, c_before, _) = features(&before[12_000..], SR);
    // send a square table while the note is held
    let mut b = TableBuilder::new();
    let table = Box::new(b.build(&cycles::square(), true));
    assert!(sender.send(0, 0, table).is_ok(), "queued");
    let during = h.render(2048, 256, &[]);
    assert!(during.iter().all(|s| s.is_finite()));
    // crossfade completes within ~8 ms (384 samples): no discontinuity larger than the
    // signal's own slew (soft saw→square at C3 with 0.3 peak)
    let max_jump = during.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(max_jump < 0.25, "click during table swap: {max_jump}");
    assert_eq!(h.synth.layer_xfade(0), 1.0);
    let after = h.render(24_000, 256, &[]);
    let (_, c_after, _) = features(&after[12_000..], SR);
    assert!(rms(&after[12_000..]) > 0.02, "note still sounding (no retrigger/cut)");
    assert!((c_after - c_before).abs() > c_before * 0.15, "spectrum changed: {c_before} -> {c_after}");
    assert_eq!(h.synth.stats().active_voices, 1);
    // the previous table came back for deallocation off the audio thread
    assert_eq!(sender.collect_retired(), 1);
    // stale generations are ignored: queue two, only the newest applies
    let t1 = Box::new(b.build(&cycles::sine(), true));
    let t2 = Box::new(b.build(&cycles::saw(), true));
    assert!(sender.send(0, 0, t1).is_ok());
    assert!(sender.send(0, 0, t2).is_ok());
    h.render(4096, 256, &[]);
    let (_, c_final, _) = features(&h.render(24_000, 256, &[])[12_000..], SR);
    assert!(c_final > c_before * 0.8, "saw (newest) should be bright, got centroid {c_final}");
    assert!(sender.collect_retired() >= 2);
}

#[test]
fn migrate_from_carries_voices_and_tables_into_a_new_instance() {
    use rawdawg_synthesizer::table_channel;
    let (mut sender, inbox) = table_channel();
    let mut old = Synth::new(Patch::default());
    old.set_table_inbox(inbox);
    old.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let mut h = Harness { synth: old, l: vec![0.0; 256], r: vec![0.0; 256], transport: TransportView::stopped(SR) };
    h.render(12_000, 256, &[(0, on(1, 60, 1.0)), (0, on(2, 64, 0.8))]);
    assert_eq!(h.synth.stats().active_voices, 2);
    let mut new = Synth::new(Patch::default());
    new.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    new.migrate_from(&mut h.synth);
    assert_eq!(h.synth.stats().active_voices, 0, "old instance is now silent");
    let mut h2 = Harness { synth: new, l: vec![0.0; 256], r: vec![0.0; 256], transport: TransportView::stopped(SR) };
    assert_eq!(h2.synth.stats().active_voices, 2);
    let cont = h2.render(2048, 256, &[]);
    assert!(rms(&cont) > 0.02, "voices keep sounding after migration");
    assert!(cont.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max) < 0.25);
    // the table inbox moved with the voices: a live table update still reaches them
    let mut b = rawdawg_dsp::wavetable::TableBuilder::new();
    assert!(sender.send(0, 0, Box::new(b.build(&rawdawg_dsp::wavetable::cycles::square(), true))).is_ok());
    h2.render(4096, 256, &[]);
    assert_eq!(sender.collect_retired(), 1);
    // releasing through the new instance works (note ids survived)
    h2.render(48_000, 256, &[(0, off(1, 60)), (0, off(2, 64))]);
    assert_eq!(h2.synth.stats().active_voices, 0);
}

#[test]
fn a_migrated_instance_glides_to_its_own_master_gain() {
    let spec = PrepareSpec::new(SR, 256, BusLayout::Stereo);
    let start = |master_db: f32| {
        let mut s = Synth::new(Patch { master_db, ..Patch::default() });
        s.prepare(&spec).unwrap();
        Harness { synth: s, l: vec![0.0; 256], r: vec![0.0; 256], transport: TransportView::stopped(SR) }
    };
    let mut h = start(-10.0);
    let held = h.render(12_000, 256, &[(0, on(1, 60, 1.0))]);
    let mut h2 = start(-30.0);
    h2.synth.migrate_from(&mut h.synth);
    assert_eq!(h2.synth.stats().active_voices, 1, "the note carried over");
    let after = h2.render(24_000, 256, &[]);
    assert!(after[..64].windows(2).chain(held[held.len() - 64..].windows(2)).all(|w| (w[1] - w[0]).abs() < 0.25), "no jump at the hand-over");
    assert!((after[0] - held[held.len() - 1]).abs() < 0.05, "starts at the old level: {} after {}", after[0], held[held.len() - 1]);
    // the new instance's −30 dB, not the old one's −10 dB (20 dB = a tenth)
    let ratio = rms(&after[12_000..]) / rms(&held[6_000..]);
    assert!((ratio - 0.1).abs() < 0.02, "level ratio {ratio}");
}

fn layer_patch(generator: rawdawg_synthesizer::patch::Generator) -> Patch {
    Patch { layers: vec![Layer::with_generator(generator)], ..Patch::default() }
}

#[test]
fn every_generator_plays_in_tune_and_finite() {
    use rawdawg_dsp::analysis::fundamental_frequency;
    use rawdawg_synthesizer::patch::*;
    let gens = [
        ("fm", Generator::Fm(FmSettings::default())),
        ("additive", Generator::Additive(AdditiveSettings::default())),
        ("additive-detuned", Generator::Additive(AdditiveSettings { detuned: true, ..AdditiveSettings::default() })),
        ("granular", Generator::Granular { settings: GranularSettings { jitter: 0.0, ..GranularSettings::default() }, source: rawdawg_dsp::wavetable::cycles::saw() }),
        ("pluck", Generator::Pluck(PluckSettings::default())),
        ("basic-pulse", Generator::Basic { wave: rawdawg_dsp::oscillator::BasicWave::Pulse, pulse_width: 0.3 }),
    ];
    for (name, g) in gens {
        let mut h = Harness::new(layer_patch(g), SR, 256);
        let buf = h.render(48_000, 256, &[(0, on(1, 57, 1.0))]);
        assert!(buf.iter().all(|s| s.is_finite()), "{name}");
        assert!(rms(&buf[4800..12_000]) > 0.01, "{name} is audible");
        let f = fundamental_frequency(&buf[4800..30_000], SR, 0.15);
        assert!((f - 220.0).abs() < 2.5, "{name}: fundamental {f}");
        assert_eq!(h.synth.stats().active_voices, 1, "{name}");
    }
}

/// One layer of each generator kind (the pitch tests' set, with a sine and Init's wavetable).
fn generators_of_every_kind() -> Vec<(&'static str, Generator)> {
    use rawdawg_synthesizer::patch::*;
    vec![
        ("sine", Generator::Basic { wave: rawdawg_dsp::oscillator::BasicWave::Sine, pulse_width: 0.5 }),
        ("wavetable", Layer::default_soft_saw().generator),
        ("fm", Generator::Fm(FmSettings::default())),
        ("additive", Generator::Additive(AdditiveSettings::default())),
        ("additive-detuned", Generator::Additive(AdditiveSettings { detuned: true, ..AdditiveSettings::default() })),
        ("granular", Generator::Granular { settings: GranularSettings { jitter: 0.0, ..GranularSettings::default() }, source: rawdawg_dsp::wavetable::cycles::saw() }),
        ("pluck", Generator::Pluck(PluckSettings::default())),
    ]
}

fn tuned(generator: Generator, coarse: i32, transpose: i32, fine: f32) -> Patch {
    Patch { layers: vec![Layer { coarse_semitones: coarse, transpose_semitones: transpose, fine_cents: fine, ..Layer::with_generator(generator) }], ..Patch::default() }
}

#[test]
fn transposition_moves_every_generator_by_its_interval() {
    use rawdawg_dsp::analysis::fundamental_frequency;
    for (name, g) in generators_of_every_kind() {
        for (t, want) in [(0, 220.0), (7, 220.0 * 2f64.powf(7.0 / 12.0)), (-5, 220.0 * 2f64.powf(-5.0 / 12.0))] {
            let mut h = Harness::new(tuned(g.clone(), 0, t, 0.0), SR, 256);
            let buf = h.render(48_000, 256, &[(0, on(1, 57, 1.0))]);
            assert!(buf.iter().all(|s| s.is_finite()), "{name} {t}");
            let f = fundamental_frequency(&buf[4800..30_000], SR, 0.15);
            assert!((f / want - 1.0).abs() < 0.01, "{name} transposed {t}: fundamental {f}, want {want}");
        }
    }
}

#[test]
fn coarse_and_transposition_render_exactly_like_their_sum_in_the_coarse_tuning() {
    for (name, g) in generators_of_every_kind() {
        for (c, t) in [(0, 7), (12, -5), (-12, 11), (24, -11)] {
            for fine in [0.0, 13.0] {
                let notes = [(0, on(1, 57, 0.9)), (2_000, on(2, 64, 0.7)), (20_000, off(1, 57))];
                let split = Harness::new(tuned(g.clone(), c, t, fine), SR, 256).render(30_000, 256, &notes);
                let folded = Harness::new(tuned(g.clone(), c + t, 0, fine), SR, 256).render(30_000, 256, &notes);
                assert!(rms(&split) > 0.005, "{name} audible");
                assert!(split.iter().zip(&folded).all(|(a, b)| a.to_bits() == b.to_bits()), "{name}: coarse {c} transpose {t} fine {fine}");
            }
        }
    }
}

#[test]
fn transposing_a_held_note_changes_its_pitch_without_a_new_note() {
    let mut h = Harness::new(sine_patch(), SR, 256);
    let id = ParamId(params::layer_param(0, params::L_TRANSPOSE));
    let d = h.synth.descriptors().iter().find(|d| d.id == id).unwrap();
    let fifth = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id, value: d.to_normalized(18.0) });
    let buf = h.render(48_000, 256, &[(0, on(1, 69, 1.0)), (24_000, fifth)]);
    let before = dominant_frequency(&buf[8_000..24_000], SR);
    let after = dominant_frequency(&buf[26_000..48_000], SR);
    assert!((before - 440.0).abs() < 0.5, "{before}");
    assert!((after - 440.0 * 2f64.powf(7.0 / 12.0)).abs() < 1.0, "a fifth up: {after}");
    assert_eq!(h.synth.stats().active_voices, 1, "the same note, still held");
    // no restart of the envelope: the level right after the change is the level before it
    let (pre, post) = (peak(&buf[23_000..24_000]), peak(&buf[24_000..24_240]));
    assert!(post > pre * 0.9, "held level {pre}, after the change {post}");
    assert_eq!(h.synth.patch().layers[0].transpose_semitones, 7);
}

#[test]
fn unison_widens_stereo_image_and_normalizes_gain() {
    let mono = sine_patch();
    let mut wide = sine_patch();
    wide.layers[0].unison = 6;
    wide.layers[0].unison_detune_cents = 30.0;
    wide.layers[0].unison_spread = 1.0;
    let mut h1 = Harness::new(mono, SR, 4096);
    let mut h2 = Harness::new(wide, SR, 4096);
    h1.render(2400, 256, &[(0, on(1, 60, 1.0))]);
    h2.render(2400, 256, &[(0, on(1, 60, 1.0))]);
    let (l1, r1) = h1.block(4096, &[]);
    let (l2, r2) = h2.block(4096, &[]);
    let diff1: f32 = l1.iter().zip(&r1).map(|(a, b)| (a - b).abs()).sum::<f32>() / 4096.0;
    let diff2: f32 = l2.iter().zip(&r2).map(|(a, b)| (a - b).abs()).sum::<f32>() / 4096.0;
    assert!(diff1 < 1e-6, "mono is identical on both sides");
    assert!(diff2 > 0.01, "unison spread differs between channels: {diff2}");
    let loud1 = rms(&l1).max(rms(&r1));
    let loud2 = rms(&l2).max(rms(&r2));
    assert!(loud2 < loud1 * 2.0, "unison does not multiply loudness: {loud1} vs {loud2}");
}

#[test]
fn lfo_vibrato_and_mod_wheel_routes_change_the_sound() {
    use rawdawg_synthesizer::patch::*;
    let mut p = sine_patch();
    p.lfos[0] = Lfo { shape: LfoShape::Sine, rate_hz: 6.0, sync_beats: 0.0, depth: 1.0, per_voice: false };
    p.mod_routes.push(ModRoute { source: ModSource::Lfo1, target: ModTarget::Pitch, depth: 1.0 / 24.0, enabled: true }); // ±1 semitone
    let mut h = Harness::new(p, SR, 256);
    let buf = h.render(48_000, 256, &[(0, on(1, 69, 1.0))]);
    // frequency measured over short windows must swing around 440 Hz
    let mut fs = Vec::new();
    for w in (8000..40_000).step_by(2000) {
        fs.push(dominant_frequency(&buf[w..w + 2048], SR));
    }
    let (lo, hi) = fs.iter().fold((f64::MAX, f64::MIN), |(lo, hi), f| (lo.min(*f), hi.max(*f)));
    assert!(hi - lo > 20.0 && lo > 400.0 && hi < 480.0, "vibrato range {lo}..{hi}");
    // mod wheel → cutoff on a bright saw
    let mut p2 = Patch { layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw)], ..Patch::default() };
    p2.filter.cutoff_hz = 300.0;
    p2.mod_routes.push(ModRoute { source: ModSource::ModWheel, target: ModTarget::Cutoff, depth: 1.0, enabled: true }); // +4 octaves at full wheel
    let mut h2 = Harness::new(p2, SR, 256);
    let dark = h2.render(24_000, 256, &[(0, on(1, 48, 1.0))]);
    let wheel = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 1, value: 1.0 });
    let bright = h2.render(24_000, 256, &[(0, wheel)]);
    let (_, c_dark, _) = features(&dark[6000..], SR);
    let (_, c_bright, _) = features(&bright[6000..], SR);
    assert!(c_bright > c_dark * 1.5, "mod wheel opened the filter: {c_dark} -> {c_bright}");
}

#[test]
fn all_generators_process_path_is_allocation_free() {
    use rawdawg_synthesizer::patch::*;
    let layers = vec![
        Layer { unison: 4, ..Layer::default_soft_saw() },
        Layer::with_generator(Generator::Fm(FmSettings::default())),
        Layer::with_generator(Generator::Granular { settings: GranularSettings::default(), source: rawdawg_dsp::wavetable::cycles::saw() }),
        Layer::with_generator(Generator::Pluck(PluckSettings::default())),
    ];
    let mut p = Patch { layers, ..Patch::default() };
    p.lfos[0].depth = 1.0;
    p.lfos[1] = Lfo { per_voice: true, depth: 1.0, shape: LfoShape::SampleHold, ..Lfo::default() };
    p.mod_routes.push(ModRoute { source: ModSource::Lfo1, target: ModTarget::Cutoff, depth: 0.5, enabled: true });
    p.mod_routes.push(ModRoute { source: ModSource::Lfo2, target: ModTarget::Pan, depth: 0.5, enabled: true });
    p.max_voices = 8;
    let mut h = Harness::new(p, SR, 1024);
    h.render(4096, 256, &[(0, on(1, 50, 1.0))]);
    let mut events: Vec<TimedEvent> = (0..12u32).map(|i| on(10 + i, 40 + i as u8 * 2, 0.8)).collect();
    events.push(TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 1, value: 0.7 }));
    events.push(TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::ChannelPressure { value: 0.5 }));
    events.push(TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::NotePressure { note_id: 11, value: 0.7 }));
    events.push(TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 74, value: 0.9 }));
    for (i, x) in rawdawg_types::events::NoteExpression::ALL.into_iter().enumerate() {
        events.push(TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::NoteExpression { note_id: 12 + i as u32, expression: x, value: 0.6 }));
    }
    events.push(TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(params::gen_param(1, params::G_FM_LEVEL2)), value: 0.8 }));
    events.push(TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(params::mod_param(5, params::MOD_ENABLED)), value: 1.0 }));
    let (_, allocs) = measure_rt(|| {
        for i in 0..60 {
            let n = [32usize, 127, 256, 1024][i % 4];
            rawdawg_types::events::sort_events(&mut events);
            let mut outs: [&mut [f32]; 2] = [&mut h.l[..n], &mut h.r[..n]];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &events, transport: &h.transport };
            h.synth.process(&mut ctx);
        }
    });
    assert_eq!(allocs, 0, "allocations with all generators active");
    assert!(h.synth.stats().nonfinite_samples == 0);
}

#[test]
fn all_sound_off_silences_only_the_channel_it_addresses() {
    // review 6157979554: All Sound Off (CC 120) on MIDI channel 0 stopped every voice of the
    // synth, a note on channel 1 too. A on channel 0 (220 Hz), A on channel 1 (880 Hz), then
    // CC 120 on channel 0: the 880 Hz note plays on
    let mut h = Harness::new(sine_patch(), SR, 256);
    let src = EventSource::MidiDevice(0);
    let low = TimedEvent::note_on(0, src, 0, 1, 57, 0.9);
    let high = TimedEvent::note_on(0, src, 1, 2, 81, 0.9);
    h.block(256, &[low, high]);
    for _ in 0..20 {
        h.block(256, &[]);
    }
    let cut = TimedEvent::new(0, src, 0, EventKind::Control { cc: 120, value: 0.0 });
    h.block(256, &[cut]);
    let mut after = Vec::new();
    for _ in 0..40 {
        after.extend(h.block(256, &[]).0);
    }
    assert!(rms(&after) > 0.05, "channel 1 still sounds");
    assert!((dominant_frequency(&after, SR) - 880.0).abs() < 5.0, "only its note: {}", dominant_frequency(&after, SR));
}

#[test]
fn all_notes_off_releases_only_the_channel_it_addresses() {
    // review 6161024506: All Notes Off (CC 123) released every note of its source, whatever
    // MIDI channel it addressed; sequenced notes all have one source, so a recorded CC 123 on
    // channel 0 also ended channel 1's note. A on 0 (220 Hz), A on 1 (880 Hz), CC 123 on 0
    let mut h = Harness::new(sine_patch(), SR, 256);
    let src = EventSource::Transport;
    h.block(256, &[TimedEvent::note_on(0, src, 0, 1, 57, 0.9), TimedEvent::note_on(0, src, 1, 2, 81, 0.9)]);
    for _ in 0..20 {
        h.block(256, &[]);
    }
    h.block(256, &[TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })]);
    // past the 220 Hz note's release
    for _ in 0..200 {
        h.block(256, &[]);
    }
    let mut after = Vec::new();
    for _ in 0..40 {
        after.extend(h.block(256, &[]).0);
    }
    assert!(rms(&after) > 0.05, "channel 1 still sounds");
    assert!((dominant_frequency(&after, SR) - 880.0).abs() < 5.0, "only its note: {}", dominant_frequency(&after, SR));
}

/// Amplitude of the `freq` component of `buf` (one Goertzel bin).
fn tone(buf: &[f32], freq: f64) -> f64 {
    let w = std::f64::consts::TAU * freq / SR;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in buf {
        let s = f64::from(x) + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    2.0 * power.max(0.0).sqrt() / buf.len() as f64
}

#[test]
fn all_notes_off_waits_for_the_sustain_pedal_of_its_channel() {
    // review 6163174319: All Notes Off (CC 123) released the addressed channel's notes with its
    // sustain pedal down; MIDI 1.0 (All Notes Off under the Hold pedal) has the pedal hold them, as it holds a note
    // off. Pedal down on channel 0, A on 0 (220 Hz) and A on 1 (880 Hz), CC 123 on 0: both
    // play on; the pedal lifts: the 220 Hz note ends, channel 1's plays on
    let mut h = Harness::new(sine_patch(), SR, 256);
    let src = EventSource::Transport;
    let pedal = |value| TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value });
    h.block(256, &[pedal(1.0), TimedEvent::note_on(0, src, 0, 1, 57, 0.9), TimedEvent::note_on(0, src, 1, 2, 81, 0.9)]);
    for _ in 0..20 {
        h.block(256, &[]);
    }
    h.block(256, &[TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })]);
    // well past the release a released note would have
    for _ in 0..200 {
        h.block(256, &[]);
    }
    let mut held = Vec::new();
    for _ in 0..40 {
        held.extend(h.block(256, &[]).0);
    }
    assert!(tone(&held, 220.0) > 0.05, "the pedal holds channel 0's note: {}", tone(&held, 220.0));
    assert!(tone(&held, 880.0) > 0.05, "channel 1 sounds: {}", tone(&held, 880.0));
    h.block(256, &[pedal(0.0)]);
    for _ in 0..200 {
        h.block(256, &[]);
    }
    let mut after = Vec::new();
    for _ in 0..40 {
        after.extend(h.block(256, &[]).0);
    }
    assert!(tone(&after, 220.0) < 0.001, "pedal up releases it: {}", tone(&after, 220.0));
    assert!(tone(&after, 880.0) > 0.05, "channel 1 still sounds: {}", tone(&after, 880.0));

    // a mono patch: the held note waits for the pedal too, and ends when it lifts
    let mut h = Harness::new(Patch { voice_mode: VoiceMode::MonoLegato, ..sine_patch() }, SR, 256);
    h.block(256, &[pedal(1.0), TimedEvent::note_on(0, src, 0, 1, 57, 0.9)]);
    h.block(256, &[TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })]);
    for _ in 0..200 {
        h.block(256, &[]);
    }
    assert!(rms(&h.block(256, &[]).0) > 0.05, "mono: the pedal holds the note");
    h.block(256, &[pedal(0.0)]);
    for _ in 0..200 {
        h.block(256, &[]);
    }
    assert_eq!(peak(&h.block(256, &[]).0), 0.0, "mono: pedal up releases it");
}

#[test]
fn in_a_mono_patch_all_notes_off_gives_the_voice_back_to_a_note_held_on_another_channel() {
    // review 6163316731: a mono patch, channel 1's note held (880 Hz), then channel 0's note
    // takes the one voice (220 Hz); a note off for it gives the voice back to channel 1's note,
    // but All Notes Off (CC 123) on channel 0 ended the voice: silence with channel 1's key
    // still down. CC 123 now does what the note off does, in both mono modes, pedal up
    let src = EventSource::Transport;
    for mode in [VoiceMode::MonoRetrigger, VoiceMode::MonoLegato] {
        let render = |end: TimedEvent| {
            let mut h = Harness::new(Patch { voice_mode: mode, ..sine_patch() }, SR, 256);
            h.block(256, &[TimedEvent::note_on(0, src, 1, 2, 81, 0.9)]);
            for _ in 0..10 {
                h.block(256, &[]);
            }
            h.block(256, &[TimedEvent::note_on(0, src, 0, 1, 57, 0.9)]);
            for _ in 0..10 {
                h.block(256, &[]);
            }
            let mut out = h.block(256, &[end]).0;
            for _ in 0..80 {
                out.extend(h.block(256, &[]).0);
            }
            out
        };
        let note_off = render(TimedEvent::note_off(0, src, 0, 1, 57));
        let all_off = render(TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }));
        let tail = &all_off[all_off.len() - 40 * 256..];
        assert!(rms(tail) > 0.05, "{mode:?}: channel 1's note sounds again");
        assert!((dominant_frequency(tail, SR) - 880.0).abs() < 5.0, "{mode:?}: {}", dominant_frequency(tail, SR));
        assert_eq!(all_off, note_off, "{mode:?}: the same as the note off");
    }
}

#[test]
fn all_notes_off_ends_the_voices_a_poly_patch_left_to_a_mono_one() {
    // a preset change from a poly patch to a mono one carries the sounding voices over (same
    // voice count); All Notes Off (CC 123) on their channel ended them before it learned the
    // mono note stack (independent review of 6163316731) and must still end them
    let src = EventSource::Transport;
    let mut h = Harness::new(sine_patch(), SR, 256);
    h.block(256, &[TimedEvent::note_on(0, src, 0, 1, 57, 0.9), TimedEvent::note_on(0, src, 0, 2, 64, 0.9)]);
    assert_eq!(h.synth.stats().active_voices, 2);
    let mut mono = Synth::new(Patch { voice_mode: VoiceMode::MonoRetrigger, ..sine_patch() });
    mono.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    mono.migrate_from(&mut h.synth);
    let mut h = Harness { synth: mono, l: vec![0.0; 256], r: vec![0.0; 256], transport: TransportView::stopped(SR) };
    assert_eq!(h.synth.stats().active_voices, 2, "carried over");
    h.block(256, &[TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })]);
    for _ in 0..200 {
        h.block(256, &[]);
    }
    assert_eq!(h.synth.stats().active_voices, 0, "ended by CC 123");
}

#[test]
fn the_engines_cancellation_of_a_source_lifts_its_sustain_pedal_and_a_patch_change_does_not() {
    // review 6163823108: the engine's cancellation of a device released its notes but left its
    // pedal down, so its next note, played with the pedal up, was held
    let src = EventSource::MidiDevice(0);
    let pedal_down = TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 });
    let mut h = Harness::new(sine_patch(), SR, 256);
    let buf = h.render(
        48_000,
        256,
        &[
            (0, pedal_down),
            (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
            (2_000, TimedEvent::note_on(0, src, 0, 1, 60, 1.0)),
            (4_000, TimedEvent::note_off(0, src, 0, 1, 60)),
        ],
    );
    assert!(rms(&buf[2_500..3_500]) > 0.02, "the note sounds");
    assert_eq!(peak(&buf[40_000..]), 0.0, "and ends at its key, no pedal holding it");
    // a note of another input held by the cancelled device's pedal ends with the lift (one
    // pedal per channel, ADR 0012)
    let mut h = Harness::new(sine_patch(), SR, 256);
    let buf =
        h.render(48_000, 256, &[(0, pedal_down), (0, on(3, 67, 1.0)), (1_000, off(3, 67)), (12_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) }))]);
    assert!(rms(&buf[8_000..11_000]) > 0.02, "held by the device's pedal");
    assert_eq!(peak(&buf[30_000..]), 0.0, "released when the cancellation lifts it");
    // review 6165370230: the cancellation of a device is a note off for its notes, so a pedal
    // another input pressed holds them, as a take replays them; the pedal's lift ends them
    let other = EventSource::TypingKeyboard;
    let other_pedal = |value| TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value });
    let mut h = Harness::new(sine_patch(), SR, 256);
    let buf = h.render(
        96_000,
        256,
        &[
            (0, other_pedal(1.0)),
            (0, TimedEvent::note_on(0, src, 0, 4, 60, 1.0)),
            (0, TimedEvent::note_on(0, src, 0, 5, 64, 1.0)),
            (1_000, TimedEvent::note_off(0, src, 0, 4, 60)),
            (12_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
            (48_000, other_pedal(0.0)),
        ],
    );
    assert!(rms(&buf[30_000..47_000]) > 0.02, "the other input's pedal holds both of the device's notes");
    assert_eq!(peak(&buf[70_000..]), 0.0, "its lift ends them");
    // a panic of everything silences every voice, pedal or not
    let mut h = Harness::new(sine_patch(), SR, 256);
    let buf = h.render(
        48_000,
        256,
        &[
            (0, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Control { cc: 64, value: 1.0 })),
            (0, TimedEvent::note_on(0, src, 0, 6, 60, 1.0)),
            (12_000, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })),
        ],
    );
    assert_eq!(peak(&buf[30_000..]), 0.0, "a panic silences what a pedal holds");
    // a mono patch, the device holding X on MIDI channel 1 and its newer Y on channel 0, a
    // pedal down on channel 1 (another input's): the cancellation ends the device's keys
    // together, the voice does not resume X to leave it held by channel 1's pedal
    let mut h = Harness::new(Patch { voice_mode: VoiceMode::MonoRetrigger, ..sine_patch() }, SR, 256);
    let buf = h.render(
        48_000,
        256,
        &[
            (0, TimedEvent::new(0, other, 1, EventKind::Control { cc: 64, value: 1.0 })),
            (0, TimedEvent::note_on(0, src, 1, 7, 60, 1.0)),
            (1_000, TimedEvent::note_on(0, src, 0, 8, 64, 1.0)),
            (6_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
        ],
    );
    assert_eq!(peak(&buf[30_000..]), 0.0, "the cancellation left a key of the device sounding");
    // the transport's cancellation (Stop, Pause) silences its notes whatever pedal is down
    let mut h = Harness::new(sine_patch(), SR, 256);
    let buf = h.render(
        48_000,
        256,
        &[
            (0, other_pedal(1.0)),
            (0, TimedEvent::note_on(0, EventSource::Transport, 0, 9, 60, 1.0)),
            (6_000, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: Some(EventSource::Transport) })),
        ],
    );
    assert_eq!(peak(&buf[30_000..]), 0.0, "Stop left the pattern's note to another input's pedal");
    // a panic of everything lifts the live inputs' pedals, not the one a playing pattern
    // recorded (independent review: the rest of the passage played dry)
    let transport = EventSource::Transport;
    let panic = TimedEvent::new(0, transport, 0, EventKind::AllNotesOff { source: None });
    let held_after_panic = |src: EventSource| {
        let mut h = Harness::new(sine_patch(), SR, 256);
        let down = TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 });
        let buf = h.render(48_000, 256, &[(0, down), (1_000, panic), (2_000, TimedEvent::note_on(0, src, 0, 1, 60, 1.0)), (4_000, TimedEvent::note_off(0, src, 0, 1, 60))]);
        rms(&buf[40_000..]) > 0.02
    };
    assert!(held_after_panic(transport), "the recorded pedal still holds the pattern's notes");
    assert!(!held_after_panic(src), "the device's pedal is lifted");
    // a change of voice mode releases the notes but keeps the pedal down: a later note is held
    let mut h = Harness::new(sine_patch(), SR, 256);
    h.render(2_048, 256, &[(0, pedal_down)]);
    assert!(h.synth.set_param(ParamId(params::VOICE_MODE), 0.5), "Poly to Mono");
    assert_eq!(h.synth.patch().voice_mode, VoiceMode::MonoRetrigger);
    let buf = h.render(48_000, 256, &[(0, TimedEvent::note_on(0, src, 0, 2, 60, 1.0)), (2_000, TimedEvent::note_off(0, src, 0, 2, 60))]);
    assert!(rms(&buf[40_000..]) > 0.02, "the pedal still holds the note");
}

/// A wavetable `Layer` of `frames` at Motion `position`.
fn wavetable_layer(frames: Vec<Vec<f32>>, position: f32) -> Layer {
    let mut layer = Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine);
    layer.generator = Generator::Wavetable { cycle: frames[0].clone(), remove_dc: true, frames, position };
    layer
}

/// Samples a table crossfade takes at `SR`.
fn xfade_samples() -> usize {
    (rawdawg_synthesizer::voice::TABLE_XFADE_S * SR as f32).ceil() as usize
}

#[test]
fn a_frame_that_motion_does_not_read_is_never_heard_while_it_fades() {
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder, cycles};
    use rawdawg_synthesizer::voice::LayerEngine;
    let silent = vec![0.0; CYCLE_LEN];
    let mut e = LayerEngine::build(&wavetable_layer(vec![silent.clone(), cycles::sine()], 0.0));
    let mut retired = 0;
    let mut retire = |_t| retired += 1;
    // the second frame replaced (by a square) while Motion reads the first, silent one
    let square = Box::new(TableBuilder::new().build(&cycles::square(), true));
    e.install_table(1, square, SR as f32, &mut retire);
    assert!(e.fading);
    for step in 0..xfade_samples() + 8 {
        for k in 0..16 {
            let v = e.read_table(0, k as f64 / 16.0, 0.0);
            assert!(v.abs() < 1e-6, "Motion 0% reads the silent frame only, also while frame 2 fades (sample {step}: {v})");
        }
        e.tick_xfade(1, &mut retire);
    }
    assert!(!e.fading && e.prev_frames.is_empty());
    assert_eq!(retired, 1, "the replaced table goes back for deallocation");
}

#[test]
fn frames_updated_one_after_the_other_each_fade_from_their_own_table() {
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder, cycles};
    use rawdawg_synthesizer::voice::LayerEngine;
    let silent = vec![0.0; CYCLE_LEN];
    let mut e = LayerEngine::build(&wavetable_layer(vec![silent.clone(), silent.clone()], 1.0));
    assert!(e.prev_frames.capacity() >= 2, "room for one fade per frame, allocated when built");
    let mut retire = |_t| {};
    let sine = TableBuilder::new().build(&cycles::sine(), true);
    let phase = 0.25;
    let full = sine.read(0, phase);
    // frame 1 starts fading to a sine; half way through, frame 2 starts too
    e.install_table(0, Box::new(sine.clone()), SR as f32, &mut retire);
    e.tick_xfade(xfade_samples() / 2, &mut retire);
    e.install_table(1, Box::new(sine.clone()), SR as f32, &mut retire);
    // at Motion 100% (frame 2): it starts from its own old (silent) table, with no jump
    assert!(e.read_table(0, phase, 1.0).abs() < 1e-6, "frame 2 starts from silence: {}", e.read_table(0, phase, 1.0));
    // at Motion 0% (frame 1): half way to the sine, as before frame 2 was replaced
    let got = e.read_table(0, phase, 0.0);
    assert!((got - full * 0.5).abs() < 0.05 * full.abs(), "frame 1 keeps its own fade: {got} vs {}", full * 0.5);
    // a second update of frame 1 while it fades waits for that fade (see the next test)
    e.install_table(0, Box::new(sine.clone()), SR as f32, &mut retire);
    assert_eq!((e.prev_frames.len(), e.next_frames.len()), (2, 1), "one fade per frame, one table waiting");
    // (the waiting table's fade starts once the running one ends, in the next tick)
    e.tick_xfade(xfade_samples() * 2, &mut retire);
    e.tick_xfade(xfade_samples() * 2, &mut retire);
    assert!(!e.fading);
    assert!((e.read_table(0, phase, 1.0) - full).abs() < 1e-6);
}

#[test]
fn a_frame_replaced_again_while_it_fades_moves_on_without_a_jump() {
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder, cycles};
    use rawdawg_synthesizer::voice::LayerEngine;
    let silent = vec![0.0; CYCLE_LEN];
    let mut e = LayerEngine::build(&wavetable_layer(vec![silent.clone(), silent.clone()], 0.0));
    let mut retired = 0;
    let mut retire = |_t| retired += 1;
    let mut b = TableBuilder::new();
    let phase = 0.25; // the sine's peak
    // silence fading toward a sine; half way through, silence again (a third, distinct table)
    e.install_table(0, Box::new(b.build(&cycles::sine(), true)), SR as f32, &mut retire);
    e.tick_xfade(xfade_samples() / 2, &mut retire);
    let before = e.read_table(0, phase, 0.0);
    assert!(before > 0.3, "half way to the sine: {before}");
    e.install_table(0, Box::new(b.build(&silent, true)), SR as f32, &mut retire);
    let after = e.read_table(0, phase, 0.0);
    assert_eq!(after, before, "no jump when the new table arrives");
    assert_eq!(e.next_frames.len(), 1, "it waits for the running fade");
    assert_eq!(e.owed_tables(), 2, "at most two tables owed per frame: the old one and the one the waiting table replaces");
    // the fade goes on to the sine, then on to the silence: never a step larger than a fade's
    let mut last = after;
    let mut largest = 0.0f32;
    for _ in 0..3 * xfade_samples() {
        e.tick_xfade(1, &mut retire);
        let v = e.read_table(0, phase, 0.0);
        largest = largest.max((v - last).abs());
        last = v;
    }
    assert!(largest < 0.01, "smooth all the way: largest step {largest}");
    assert!(last.abs() < 1e-6, "ends on the last table sent (silence): {last}");
    assert!(!e.fading && e.next_frames.is_empty());
    assert_eq!(retired, 2, "the two replaced tables went back");
}

#[test]
fn a_burst_of_table_updates_never_allocates_on_the_audio_thread() {
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder, cycles};
    use rawdawg_synthesizer::patch::{MAX_FRAMES, MAX_LAYERS};
    use rawdawg_synthesizer::table_channel;
    // every layer a wavetable of the most frames: the most fades a synth can run
    let mut patch = Patch::default();
    let frames: Vec<Vec<f32>> = (0..MAX_FRAMES).map(|_| cycles::sine()).collect();
    patch.layers = (0..MAX_LAYERS).map(|_| wavetable_layer(frames.clone(), 0.5)).collect();
    patch.validate().expect("a valid patch");
    let (mut sender, inbox) = table_channel();
    let mut synth = Synth::new(patch);
    synth.set_table_inbox(inbox);
    synth.prepare(&PrepareSpec::new(SR, 2048, BusLayout::Stereo)).unwrap();
    let mut h = Harness { synth, l: vec![0.0; 2048], r: vec![0.0; 2048], transport: TransportView::stopped(SR) };
    h.render(2048, 256, &[(0, on(1, 48, 1.0))]);
    let mut b = TableBuilder::new();
    let tables: Vec<rawdawg_dsp::wavetable::MipTable> = [cycles::square(), cycles::saw(), vec![0.0; CYCLE_LEN]].iter().map(|c| b.build(c, true)).collect();
    // a burst: eight updates to distinct frames before each short callback, nothing collecting
    // the retired tables, then a long callback in which every fade ends; again and again
    let sizes = [32usize, 32, 32, 32, 32, 384, 17, 64, 1024, 5];
    let mut allocs = 0;
    let mut slot = 0usize;
    for round in 0..200 {
        for _ in 0..8 {
            let (layer, frame) = (slot % MAX_LAYERS, (slot / MAX_LAYERS) % MAX_FRAMES);
            // (the queue refuses what does not fit: the updates wait, as the app's do)
            let _ = sender.send(layer, frame, Box::new(tables[slot % tables.len()].clone()));
            slot += 1;
        }
        let n = sizes[round % sizes.len()];
        let (_, a) = measure_rt(|| {
            let mut outs: [&mut [f32]; 2] = [&mut h.l[..n], &mut h.r[..n]];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &[], transport: &h.transport };
            h.synth.process(&mut ctx);
        });
        allocs += a;
    }
    assert_eq!(allocs, 0, "no allocation in the callback, whatever the burst");
    // once the app collects, every table comes back and the queue moves again
    let mut back = 0;
    for _ in 0..400 {
        back += sender.collect_retired();
        h.block(256, &[]);
    }
    assert!(back > 0, "the replaced tables come back for deallocation");
    assert!(h.l[..256].iter().all(|s| s.is_finite()));
}

#[test]
fn a_table_update_naming_no_frame_comes_back_instead_of_being_freed_in_the_callback() {
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder};
    use rawdawg_synthesizer::patch::MAX_FRAMES;
    use rawdawg_synthesizer::table_channel;
    let (mut sender, inbox) = table_channel();
    let mut synth = Synth::new(Patch::default());
    synth.set_table_inbox(inbox);
    synth.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let mut h = Harness { synth, l: vec![0.0; 256], r: vec![0.0; 256], transport: TransportView::stopped(SR) };
    let silent = TableBuilder::new().build(&vec![0.0; CYCLE_LEN], true);
    // more than the retire queue holds, nothing collecting: each one's table must wait, not be
    // freed on the audio thread
    let mut sent = 0;
    let mut allocs = 0;
    for _ in 0..4 {
        while sender.send(0, MAX_FRAMES, Box::new(silent.clone())).is_ok() {
            sent += 1;
        }
        let (_, a) = measure_rt(|| {
            let mut outs: [&mut [f32]; 2] = [&mut h.l[..256], &mut h.r[..256]];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(256, &mut outs), events: &[], transport: &h.transport };
            h.synth.process(&mut ctx);
        });
        allocs += a;
    }
    assert!(sent > 16, "more updates than the retire queue holds: {sent}");
    assert_eq!(allocs, 0, "no table freed in the callback");
    let mut back = 0;
    for _ in 0..20 {
        back += sender.collect_retired();
        h.block(256, &[]);
    }
    assert_eq!(back, sent, "every table sent came back to be freed off the audio thread");
}

#[test]
fn a_table_for_a_frame_the_layer_does_not_have_edits_no_other_frame() {
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder, cycles};
    use rawdawg_synthesizer::voice::LayerEngine;
    let silent = vec![0.0; CYCLE_LEN];
    // two silent frames, Motion on the last
    let mut e = LayerEngine::build(&wavetable_layer(vec![silent.clone(), silent.clone()], 1.0));
    let mut retired = 0;
    let mut retire = |_t| retired += 1;
    let sine = Box::new(TableBuilder::new().build(&cycles::sine(), true));
    // a stale update for frame 2 (the sound had three)
    e.install_table(2, sine, SR as f32, &mut retire);
    assert!(!e.fading, "no frame fades");
    e.tick_xfade(xfade_samples() * 2, &mut retire);
    assert_eq!(retired, 1, "the table goes back");
    let peak = (0..64).map(|i| e.read_table(0, i as f64 / 64.0, 1.0).abs()).fold(0.0f32, f32::max);
    assert!(peak < 1e-6, "the last frame is still silent: {peak}");
}

/// 64 voices, four layers of four unison voices: exactly the oscillator budget.
fn patch_at_the_oscillator_budget() -> Patch {
    let mut p = Patch { max_voices: 64, ..Patch::default() };
    p.layers = (0..4).map(|_| Layer { unison: 4, ..Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
    p.validate().unwrap();
    p
}

#[test]
fn writes_that_cross_the_oscillator_budget_lower_the_voices_played_and_saved_in_any_order() {
    let d = |id: u32| params::DESCRIPTORS.iter().find(|d| d.id.0 == id).unwrap();
    let unison = params::layer_param(0, params::L_UNISON);
    let enabled = params::layer_param(3, params::L_ENABLED);
    let write = |s: &mut Synth, id: u32, phys: f64| assert!(s.set_param(ParamId(id), d(id).to_normalized(phys)));
    let prepared = || {
        let mut s = Synth::new(patch_at_the_oscillator_budget());
        s.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        s
    };
    // one more unison voice on layer 0: 17 oscillators a note, so 60 voices
    let mut s = prepared();
    let ((), allocs) = measure_rt(|| write(&mut s, unison, 4.0));
    assert_eq!(allocs, 0);
    assert_eq!(s.patch().max_voices, 60);
    let saved = s.save_state();
    assert!(Patch::from_json(&saved).is_ok(), "what is saved opens again");
    let mut reopened = Synth::default();
    reopened.load_state(&saved).unwrap();
    reopened.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    // back to four: the 64 asked for again
    write(&mut s, unison, 3.0);
    assert_eq!(s.patch().max_voices, 64);
    // several writes that interact end the same in any order
    let writes = [(params::MAX_VOICES, 63.0), (unison, 7.0), (enabled, 0.0)];
    let mut ends = Vec::new();
    for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2], [1, 2, 0]] {
        let mut s = prepared();
        for i in order {
            write(&mut s, writes[i].0, writes[i].1);
        }
        s.patch().validate().unwrap();
        ends.push(s.save_state());
    }
    assert!(ends.windows(2).all(|w| w[0] == w[1]), "the order of the writes does not matter");
    assert_eq!(Patch::from_json(&ends[0]).unwrap().max_voices, 1024 / (8 + 4 + 4));
}

#[test]
fn held_voices_beyond_what_the_oscillator_budget_leaves_stop_rendering_when_unison_goes_up() {
    // review 6385591635: 64 notes held at the budget, then one more unison voice on a layer
    let mut h = Harness::new(patch_at_the_oscillator_budget(), SR, 256);
    let notes: Vec<TimedEvent> = (0..64u32).map(|i| on(i + 1, 24 + i as u8, 0.8)).collect();
    h.block(256, &notes);
    h.block(256, &[]);
    assert_eq!(h.synth.rendering_voices(), (64, 0));
    let unison = params::layer_param(0, params::L_UNISON);
    let d = params::DESCRIPTORS.iter().find(|d| d.id.0 == unison).unwrap();
    let write = TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(unison), value: d.to_normalized(4.0) });
    let budget = |h: &Harness| {
        let (playing, fading) = h.synth.rendering_voices();
        let per_note = h.synth.patch().unison_voices() as usize;
        assert!(playing <= h.synth.patch().max_voices as usize && fading <= rawdawg_synthesizer::synth::SPARE_VOICES, "{playing} playing, {fading} fading");
        assert!(playing * per_note <= 1024, "{playing} voices × {per_note} oscillators");
        (playing, fading)
    };
    let events = [write];
    let Harness { synth, l, r, transport } = &mut h;
    let mut outs: [&mut [f32]; 2] = [&mut l[..16], &mut r[..16]];
    let mut ctx = ProcessContext { audio: AudioBlock::output_only(16, &mut outs), events: &events, transport };
    let ((), allocs) = measure_rt(|| synth.process(&mut ctx));
    assert_eq!(allocs, 0);
    assert_eq!(budget(&h), (60, 4), "the 4 oldest fade out as stolen voices do");
    // a note whose voice fades out, released and played again (the same note) before its fade
    // ends: it retriggers that voice, and the count holds (reviews 6385876837, 6386166498)
    h.block(16, &[off(1, 24), on(1, 24, 0.8)]);
    budget(&h);
    assert_eq!(h.synth.rendering_voices().0, 60);
    // the fades end; 60 notes go on
    for _ in 0..40 {
        h.block(16, &[]);
        budget(&h);
    }
    assert_eq!(h.synth.rendering_voices(), (60, 0));
    // enabling no more layers but lowering the count: the same at once
    let voices = params::DESCRIPTORS.iter().find(|d| d.id.0 == params::MAX_VOICES).unwrap();
    h.block(16, &[TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(params::MAX_VOICES), value: voices.to_normalized(19.0) })]);
    assert_eq!(budget(&h), (20, 8), "40 stolen: 8 fade, the older 32 end at once");
    // a burst of new notes while those fade: each takes a voice within the count
    let burst: Vec<TimedEvent> = (0..30u32).map(|i| on(100 + i, 30 + i as u8, 0.8)).collect();
    h.block(16, &burst);
    assert_eq!(budget(&h).0, 20, "20 play, and no more than 8 fade");
    for _ in 0..40 {
        h.block(16, &[]);
        budget(&h);
    }
    assert_eq!(h.synth.rendering_voices(), (20, 0));
}

#[test]
fn unison_writes_at_the_same_sample_that_end_within_the_budget_end_no_held_note() {
    // review 6386542344: 64 notes held at the budget; layer 1 to three unison voices and layer 0
    // to five, in the order a block's slots come (layer 0 first) or in two blocks
    let d = |id: u32| params::DESCRIPTORS.iter().find(|d| d.id.0 == id).unwrap();
    let write = |id: u32, phys: f64| TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(id), value: d(id).to_normalized(phys) });
    let (zero, one) = (params::layer_param(0, params::L_UNISON), params::layer_param(1, params::L_UNISON));
    let held = || {
        let mut h = Harness::new(patch_at_the_oscillator_budget(), SR, 256);
        let notes: Vec<TimedEvent> = (0..64u32).map(|i| on(i + 1, 24 + i as u8, 0.8)).collect();
        h.block(256, &notes);
        h.block(16, &[]);
        h
    };
    let mut together = held();
    together.block(16, &[write(zero, 4.0), write(one, 2.0)]);
    let mut apart = held();
    apart.block(16, &[write(one, 2.0)]);
    apart.block(16, &[write(zero, 4.0)]);
    for (name, h) in [("one block", &together), ("two blocks", &apart)] {
        assert_eq!(h.synth.rendering_voices(), (64, 0), "{name}: every held note plays on");
        assert_eq!(h.synth.stats().stolen_voices, 0, "{name}");
    }
}
