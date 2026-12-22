use super::*;
use std::{os::unix::fs::symlink, process::Command};
fn run(c: &mut Command) -> Result<()> {
    let q = c.output()?;
    ensure!(q.status.success(), "{}", String::from_utf8_lossy(&q.stderr));
    Ok(())
}
#[test]
fn complete_native_archive_precedence() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().canonicalize()?;
    let early = root.join("early");
    let late = root.join("late");
    fs::create_dir(&early)?;
    fs::create_dir(&late)?;
    let asm = root.join("start.s");
    let o = root.join("start.o");
    let exe = root.join("demo");
    let dep = root.join("link.d");
    fs::write(&asm,".text\n.global _start\n_start: call number\nmov %eax,%edi\nmov $60,%eax\nsyscall\n.section .note.GNU-stack,\"\",@progbits\n")?;
    run(Command::new("cc").arg("-c").arg(&asm).arg("-o").arg(&o))?;
    let build = |dir: &Path, n: u32| -> Result<()> {
        let src = root.join("number.c");
        let obj = root.join("number.o");
        fs::write(&src, format!("int number(void){{return {n};}}"))?;
        run(Command::new("cc")
            .args(["-fPIC", "-c"])
            .arg(src)
            .arg("-o")
            .arg(&obj))?;
        run(Command::new("ar")
            .arg("rcs")
            .arg(dir.join("libchosen.a"))
            .arg(obj))
    };
    build(&late, 7)?;
    let args = [
        "-flavor",
        "gnu",
        "--nostdlib",
        "--no-dependent-libraries",
        "-m",
        "elf_x86_64",
        "-o",
        exe.to_str().unwrap(),
        o.to_str().unwrap(),
        "-Bstatic",
        "-l",
        "chosen",
        "-L",
        early.to_str().unwrap(),
        "-L",
        late.to_str().unwrap(),
    ]
    .map(str::to_owned);
    let plan = SearchPlan::from_explicit_lld(&args)?;
    let ld =
        std::env::var_os("KIRI_TEST_LLD").context("set KIRI_TEST_LLD to the native rust-lld")?;
    let check = |code: i32| -> Result<SearchSnapshot> {
        let pre = plan.observe()?;
        run(Command::new(&ld)
            .args(&args)
            .arg(format!("--dependency-file={}", dep.display())))?;
        let paths = super::super::depfile_link::linker_deps(&fs::read(&dep)?, &exe)?;
        ensure!(pre.matches_link_depfile(&paths) && pre.current(&plan)?);
        ensure!(Command::new(&exe).status()?.code() == Some(code));
        Ok(pre)
    };
    let first = check(7)?;
    assert_eq!(first.rows[0].absent, [early.join("libchosen.a")]);
    for n in 0..50 {
        let p = early.join(format!("noise-{n}.a"));
        fs::write(&p, b"not selected")?;
        fs::remove_file(p)?;
    }
    fs::write(early.join("libchosen_other.a"), b"irrelevant")?;
    assert!(first.current(&plan)?);
    assert_eq!(first.component()?, check(7)?.component()?);
    let selected = late.join("libchosen.a");
    let orig = fs::read(&selected)?;
    let old_mtime = selected.metadata()?.modified()?;
    build(&late, 8)?;
    File::options()
        .write(true)
        .open(&selected)?
        .set_modified(old_mtime)?;
    assert!(!first.current(&plan)?);
    check(8)?;
    fs::write(&selected, orig)?;
    assert!(first.current(&plan)?);
    build(&early, 8)?;
    assert!(!first.current(&plan)?);
    let next = check(8)?;
    assert_eq!(next.rows[0].selected.path, early.join("libchosen.a"));
    assert!(!first.matches_link_depfile(&[early.join("libchosen.a")]));
    println!(
        "stock 7, unrelated churn 7, selected edit 8, earlier archive 8; first {} second {}",
        first.component()?.hash,
        next.component()?.hash
    );
    Ok(())
}
#[test]
fn exact_names_explicit_archives_and_dynamic_precedence() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path().canonicalize()?;
    let a = d.join("libx.a");
    fs::write(&a, b"!<arch>\n")?;
    let sv = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let dp = d.to_str().unwrap();
    let ap = a.to_str().unwrap();
    let ops = sv(&["--library-path", dp, "-lx", "-Bstatic", "-l:libx.a", ap]);
    let plan = SearchPlan::from_search_operands(&ops)?;
    let first = plan.observe()?;
    assert_eq!(first.rows.len(), 3);
    assert_eq!(first.rows[0].absent, [d.join("libx.so")]);
    assert!(first.rows[1].absent.is_empty() && first.rows[2].absent.is_empty());
    fs::write(d.join("libx.so"), "GROUP ( libx.a )")?;
    assert!(plan.observe().is_err());
    fs::remove_file(d.join("libx.so"))?;
    symlink(d.join("gone"), d.join("libx.so"))?;
    assert!(plan.observe().is_err());
    fs::write(&a, b"!<thin>\n")?;
    assert!(SearchPlan::from_search_operands(&sv(&[ap]))?
        .observe()
        .is_err());
    for args in [
        vec!["-l", ""],
        vec!["-l", "../hidden"],
        vec!["-L", "relative", "-lx"],
        vec!["@file"],
        vec!["-T", "script"],
        vec!["--sysroot=/sdk"],
        vec!["--push-state"],
        vec!["-L", "=lib", "-lx"],
    ] {
        assert!(SearchPlan::from_search_operands(&sv(&args)).is_err())
    }
    for args in [
        vec!["-o", ap, "-l", "x"],
        vec![
            "--nostdlib",
            "--no-dependent-libraries",
            "-o",
            ap,
            "-T",
            "x",
            "-l",
            "x",
        ],
        vec![
            "--nostdlib",
            "--no-dependent-libraries",
            "-o",
            ap,
            "--start-group",
            "-l",
            "x",
        ],
    ] {
        assert!(SearchPlan::from_explicit_lld(&sv(&args)).is_err())
    }
    Ok(())
}
