//! Injection point for hosted third-party plugins (PLUGIN_API.md §3).
//!
//! The engine never loads plugin binaries itself; the app hands it a provider that
//! turns a non-native [`Instance`](rawdawg_project::Instance) into a prepared
//! processor whose realtime half is ready for the plan. Instances the provider
//! does not know (missing plugin, safe mode) become stand-ins with their state
//! preserved (`CompileOutput::missing_plugins`).
//!
//! An export's render gets the plugins the same way, as processors made beforehand on the
//! main thread ([`PreparedExternals`], ADR 0025).

use rawdawg_dsp::processor::{PrepareSpec, Processor};
use rawdawg_types::InstanceId;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginRole {
    Instrument,
    Insert,
}

pub trait ExternalPlugins {
    /// A processor for a non-native instance, already activated for `spec`, or `Ok(None)`
    /// when the plugin is unavailable (stand-in). `Err` aborts the compile with a message.
    fn instantiate(&mut self, inst: &rawdawg_project::Instance, role: PluginRole, spec: &PrepareSpec) -> Result<Option<Box<dyn Processor>>, String>;

    /// Why there is no processor for `inst`, in words for the user, when the provider knows
    /// (an export names it with the plugin it leaves out).
    fn why_not(&self, _inst: &rawdawg_project::Instance) -> Option<String> {
        None
    }
}

/// No hosting (tools and tests without a plugin host): every external instance is a stand-in.
pub struct NoExternals;

impl ExternalPlugins for NoExternals {
    fn instantiate(&mut self, _inst: &rawdawg_project::Instance, _role: PluginRole, _spec: &PrepareSpec) -> Result<Option<Box<dyn Processor>>, String> {
        Ok(None)
    }
}

/// Processors made beforehand, one for each instance, handed over as they are (ADR 0025).
///
/// An export renders on a thread of its own, and a hosted plugin is created and activated on
/// the main thread: so the program makes a copy of each plugin there, for the configuration
/// the export renders with ([`crate::offline::OfflineOptions::prepare_spec`]), and gives the
/// audio halves to the render in this. An instance without a processor here is a stand-in,
/// named with the reason it was given. What the compile does not take is dropped with this, on
/// the render's thread, as a plan's processors are.
#[derive(Default)]
pub struct PreparedExternals {
    processors: HashMap<InstanceId, Box<dyn Processor>>,
    reasons: HashMap<InstanceId, String>,
}

impl PreparedExternals {
    /// The processor instance `id` plays with.
    pub fn insert(&mut self, id: InstanceId, processor: Box<dyn Processor>) {
        self.reasons.remove(&id);
        self.processors.insert(id, processor);
    }

    /// Instance `id` has no processor, for `reason`.
    pub fn leave_out(&mut self, id: InstanceId, reason: String) {
        self.processors.remove(&id);
        self.reasons.insert(id, reason);
    }

    /// The processors still to hand over.
    pub fn len(&self) -> usize {
        self.processors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.processors.is_empty()
    }
}

impl ExternalPlugins for PreparedExternals {
    fn instantiate(&mut self, inst: &rawdawg_project::Instance, _role: PluginRole, _spec: &PrepareSpec) -> Result<Option<Box<dyn Processor>>, String> {
        // (made for another configuration, it refuses the plan's in `prepare`: the compile fails)
        Ok(self.processors.remove(&inst.id))
    }

    fn why_not(&self, inst: &rawdawg_project::Instance) -> Option<String> {
        self.reasons.get(&inst.id).cloned()
    }
}
