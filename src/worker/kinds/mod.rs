//! The kinds of commands Kiri knows, one file each.
pub mod archive;
pub mod compile;
pub mod launcher;
pub mod script_run;

use super::{executor::Request, services::Services};

/// What to do with a command.
pub enum Kind<'a> {
    Compile(Box<compile::Compile<'a>>),
    Script(Box<script_run::Script<'a>>),
    /// Run it as it is.
    Other,
}
/// Decide, without running the command.
pub fn recognise<'a>(services: &'a Services, request: &'a Request) -> Kind<'a> {
    if request.script {
        let script = script_run::recognise(services, request);
        return script.map_or(Kind::Other, |s| Kind::Script(Box::new(s)));
    }
    compile::recognise(services, request).map_or(Kind::Other, |c| Kind::Compile(Box::new(c)))
}
