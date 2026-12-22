#![feature(rustc_private)]
extern crate rustc_driver;
extern crate rustc_interface;
extern crate rustc_middle;
use rustc_driver::{Callbacks,Compilation};
struct Query;
impl Callbacks for Query {fn after_analysis<'tcx>(&mut self,_:&rustc_interface::interface::Compiler,tcx:rustc_middle::ty::TyCtxt<'tcx>)->Compilation{
 let mut candidates=tcx.crates(()).iter().copied().filter(|&n|tcx.crate_name(n).as_str()==std::env::var("INSPECT_CRATE").expect("target name"));let n=candidates.next().expect("missing inspected crate");assert!(candidates.next().is_none());let libs=tcx.native_libraries(n);println!("request_count={}",libs.len());for l in libs {println!("name={:?} kind={:?} verbatim={:?} filename={:?} cfg={:?}", l.name.as_str(),l.kind,l.verbatim,l.filename,l.cfg);}Compilation::Stop}}
fn main(){rustc_driver::run_compiler(&std::env::args().collect::<Vec<_>>(),&mut Query)}