//! The kinds of commands Kiri knows, one file each.
mod archive;
pub mod compile;
pub mod harness;
pub mod launcher;
pub mod script_run;

use super::{executor::Request, services::Services};
use std::path::PathBuf;

/// What to do with a command.
pub enum Kind<'a> {
    Compile(Box<compile::Compile<'a>>),
    Script(script_run::Script<'a>),
    /// Compile it with kept state. This is its dep-info file.
    Harness(PathBuf),
    /// Run it as it is.
    Other,
}
/// Decide, without running the command.
pub fn recognise<'a>(services: &'a Services, request: &'a Request) -> Kind<'a> {
    if request.script {
        let script = script_run::recognise(services, request);
        return script.map_or(Kind::Other, Kind::Script);
    }
    if let Some(depfile) = harness::selected(request).filter(|_| !request.wrapped()) {
        return Kind::Harness(depfile);
    }
    compile::recognise(services, request).map_or(Kind::Other, |c| Kind::Compile(Box::new(c)))
}
