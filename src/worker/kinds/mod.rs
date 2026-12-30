//! The kinds of commands Kiri knows, one file each.
pub mod archive;
pub mod compile;
pub mod doctest;
pub mod launcher;
pub mod script_run;
pub mod whole;

use super::{executor::Request, services::Services};
use std::sync::Arc;

/// What to do with a command.
pub enum Kind {
    Compile(Arc<compile::Compile>),
    Script(Arc<script_run::Script>),
    /// Run it as it is.
    Other,
}
/// Decide, without running the command.
pub fn recognise(services: &'static Services, request: &Arc<Request>) -> Kind {
    if request.script {
        let script = script_run::recognise(services, request);
        return script.map_or(Kind::Other, |s| Kind::Script(Arc::new(s)));
    }
    compile::recognise(services, request).map_or(Kind::Other, |c| Kind::Compile(Arc::new(c)))
}
