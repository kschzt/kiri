use super::*;
use std::process::Command;
fn cmd(c: &mut Command) -> Result<()> {
    let z = c.output()?;
    ensure!(z.status.success(), "{}", String::from_utf8_lossy(&z.stderr));
    Ok(())
}
#[test]
#[cfg_attr(not(target_arch = "x86_64"), ignore = "links x86-64 assembly")]
fn actual_lld_nested_group() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().canonicalize()?;
    let dirs = ["early", "scripts", "cwd", "late"].map(|s| root.join(s));
    for d in &dirs {
        fs::create_dir(d)?
    }
    let [early, scripts, cwd, late] = &dirs;
    let archive = |d: &Path, n: u32| -> Result<()> {
        let c = root.join("n.c");
        let o = root.join("n.o");
        fs::write(&c, format!("int number(void){{return {n};}}"))?;
        cmd(Command::new("cc").arg("-c").arg(c).arg("-o").arg(&o))?;
        cmd(Command::new("ar")
            .arg("rcs")
            .arg(d.join("libchosen.a"))
            .arg(o))
    };
    archive(late, 7)?;
    let outer = scripts.join("libouter.so");
    fs::write(&outer,"/* sample */ OUTPUT_FORMAT(elf64-x86-64) GROUP ( delegate.so AS_NEEDED ( -l:libempty.a ) )")?;
    fs::write(cwd.join("delegate.so"), "GROUP ( -lchosen )")?;
    fs::write(late.join("libempty.a"), b"!<arch>\n")?;
    let asm = root.join("start.s");
    let o = root.join("start.o");
    let exe = root.join("demo");
    let dep = root.join("actual.d");
    fs::write(&asm,".text\n.global _start\n_start: call number\nmov %eax,%edi\nmov $60,%eax\nsyscall\n.section .note.GNU-stack,\"\",@progbits\n")?;
    cmd(Command::new("cc").arg("-c").arg(&asm).arg("-o").arg(&o))?;
    let a = vec![
        "-flavor".into(),
        "gnu".into(),
        "--nostdlib".into(),
        "--no-dependent-libraries".into(),
        "-m".into(),
        "elf_x86_64".into(),
        "-o".into(),
        exe.to_str().unwrap().into(),
        o.to_str().unwrap().into(),
        format!("-L{}", early.display()),
        format!("-L{}", scripts.display()),
        format!("-L{}", late.display()),
        "-louter".into(),
        format!("--dependency-file={}", dep.display()),
    ];
    let host = format!(
        "lib/rustlib/{}-unknown-linux-gnu/bin/rust-lld",
        std::env::consts::ARCH
    );
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()?;
    let linker = Path::new(String::from_utf8(sysroot.stdout)?.trim()).join(host);
    let mut memo = NativeBytes::default();
    for (p, _) in Groups::resolve(cwd, &a)?.selections() {
        let p = p.canonicalize()?;
        let st = crate::worker::tool_cache::stamp(&p.metadata()?);
        memo.0
            .insert((p.clone(), st), Blob::read(std::fs::File::open(p)?)?);
    }
    let check = |code: i32| -> Result<Groups> {
        let g = Groups::resolve_with(cwd, &a, &memo)?;
        ensure!(g.component()? == Groups::resolve(cwd, &a)?.component()?);
        cmd(Command::new(&linker).current_dir(cwd).args(&a))?;
        let paths = crate::worker::depfile_link::linker_deps(&fs::read(&dep)?, &exe)?;
        let paths = paths.into_iter().map(|p| cwd.join(p)).collect::<Vec<_>>();
        ensure!(g.joins(&paths)?, "unexpected depfile: {paths:?}");
        ensure!(Command::new(&exe).status()?.code() == Some(code));
        Ok(g)
    };
    let first = check(7)?;
    let same = |g: &Groups| -> Result<bool> { Ok(Groups::resolve(cwd, &a)? == *g) };
    assert!(first.absences().any(|p| p == scripts.join("delegate.so")));
    fs::write(early.join("unrelated.a"), b"x")?;
    assert!(same(&first)? && first.component()? == check(7)?.component()?);
    let old = fs::read(late.join("libchosen.a"))?;
    archive(late, 8)?;
    assert!(!same(&first)?);
    check(8)?;
    fs::write(late.join("libchosen.a"), old)?;
    assert!(same(&first)?);
    archive(early, 9)?;
    assert!(!same(&first)?);
    check(9)?;
    fs::remove_file(early.join("libchosen.a"))?;
    fs::write(scripts.join("delegate.so"), "GROUP ( -l:libchosen.a )")?;
    assert!(!same(&first)?);
    check(7)?;
    fs::write(scripts.join("delegate.so"), "GROUP ( libouter.so )")?;
    assert!(Groups::resolve(cwd, &a).is_err());
    println!("nested archive 7; unrelated 7; selected edit 8; earlier candidate 9; script-directory precedence 7; cycle refused");
    Ok(())
}
#[test]
fn unsupported_is_not_empty() {
    for s in [
        "GROUP ( )",
        "GROUP ( -la ) SEARCH_DIR(/etc)",
        "INPUT(foo)",
        "GROUP ( INCLUDE other )",
        "GROUP ( AS_NEEDED( ) )",
        "GROUP ( 'q' )",
        "/* unclosed",
        "OUTPUT_FORMAT(elf32-i386) GROUP ( libone.so )",
    ] {
        assert!(script(s.as_bytes()).is_err(), "{s}")
    }
}

#[test]
fn options_are_ordered_and_files_are_not_silently_discarded() -> Result<()> {
    let t = tempfile::tempdir()?;
    let cwd = t.path().canonicalize()?;
    let archive = cwd.join("libunit.a");
    fs::write(&archive, b"!<arch>\n")?;
    let flags = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let a = flags(&[
        "--warn-common",
        "-O1",
        "--whole-archive",
        archive.to_str().unwrap(),
        "--no-whole-archive",
        archive.to_str().unwrap(),
        "--discard-none",
    ]);
    let g = Groups::resolve(&cwd, &a)?;
    ensure!(g.edges.len() == 2 && g.edges[0].whole_archive && !g.edges[1].whole_archive);
    for (pos, value) in [(0, "--no-undefined"), (1, "-O2"), (2, "--no-whole-archive")] {
        let mut changed = a.clone();
        changed[pos] = value.into();
        ensure!(g.component()? != Groups::resolve(&cwd, &changed)?.component()?);
    }
    for v in [
        vec!["@flags.rsp"],
        vec!["--version-script=rules.ver"],
        vec!["-T", "rules.ld"],
        vec!["--load-pass-plugin=external.so"],
    ] {
        ensure!(Groups::resolve(&cwd, &flags(&v)).is_err());
    }
    let plugin = cwd.join("plugin.so");
    fs::write(&plugin, b"test-A")?;
    let pa = flags(&["-plugin", plugin.to_str().unwrap()]);
    let before = Groups::resolve(&cwd, &pa)?;
    fs::write(&plugin, b"test-B")?;
    ensure!(before != Groups::resolve(&cwd, &pa)?);
    Ok(())
}
