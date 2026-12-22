use std::{cell::RefCell, collections::BTreeMap, time::Instant};
struct Ledger {
    start: Instant,
    last: Instant,
    stack: Vec<&'static str>,
    ns: BTreeMap<&'static str, u64>,
    bytes: BTreeMap<&'static str, u64>,
}
thread_local! {static T:RefCell<Option<Ledger>>=const{RefCell::new(None)};}
impl Ledger {
    fn tick(&mut self, now: Instant) {
        *self
            .ns
            .entry(*self.stack.last().unwrap_or(&"setup_other"))
            .or_default() += now.duration_since(self.last).as_nanos() as u64;
        self.last = now;
    }
}
pub(crate) struct Unit;
impl Unit {
    pub fn begin() -> Self {
        if std::env::var_os("KIRI_NATIVE_METRICS").is_some() {
            let t = Instant::now();
            T.with(|x| {
                *x.borrow_mut() = Some(Ledger {
                    start: t,
                    last: t,
                    stack: vec![],
                    ns: BTreeMap::new(),
                    bytes: BTreeMap::new(),
                })
            });
        }
        Self
    }
}
impl Drop for Unit {
    fn drop(&mut self) {
        T.with(|x|if let Some(mut g)=x.borrow_mut().take(){let t=Instant::now();g.tick(t);super::editable::installed_event(serde_json::json!({"phase":"exclusive_hit_clock","wall_ns":t.duration_since(g.start).as_nanos() as u64,"exclusive_ns":g.ns,"read_bytes":g.bytes}));})
    }
}
pub(crate) struct Span;
pub(crate) fn span(k: &'static str) -> Span {
    T.with(|x| {
        if let Some(g) = x.borrow_mut().as_mut() {
            g.tick(Instant::now());
            g.stack.push(k)
        }
    });
    Span
}
impl Drop for Span {
    fn drop(&mut self) {
        T.with(|x| {
            if let Some(g) = x.borrow_mut().as_mut() {
                g.tick(Instant::now());
                g.stack.pop();
            }
        });
    }
}
pub(crate) fn bytes(k: &'static str, n: u64) {
    T.with(|x| {
        if let Some(g) = x.borrow_mut().as_mut() {
            *g.bytes.entry(k).or_default() += n;
        }
    });
}
