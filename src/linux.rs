mod cargo;
#[cfg(feature = "offline-proof")]
mod disk;
mod explain;
mod leaves;
mod local;
#[cfg(all(test, feature = "offline-proof", target_os = "linux"))]
mod local_hot_tests;
mod nextest;
mod policy;
#[cfg(all(feature = "native-wrapper", target_os = "linux"))]
mod project_config;
#[cfg(target_os = "linux")]
mod publish;
mod sdk;
mod test_cache;
mod units;
mod vendor;
mod warm;
#[cfg(not(feature = "offline-proof"))]
use cargo_kiri::remote::Remote;
#[cfg(feature = "offline-proof")]
use disk::Remote;

use cargo::{Built, Launch, Request};
use serde_json::json;
use std::time::Instant;
use policy::Policy;

use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

const META: &str = "kiri.inventory";
const ACTION: &str = "cargo";

async fn record(remote: &Remote, digest: &Blob, _scratch: &Path) -> Result<Vec<u8>> {
    ensure!(digest.size <= 96 << 20, "record bound");
    #[cfg(feature = "offline-proof")]
    {
        remote.record(digest)
    }
    #[cfg(not(feature = "offline-proof"))]
    {
        remote
            .fetch(&BTreeMap::from([(digest.clone(), _scratch.to_owned())]))
            .await?;
        Ok(fs::read(_scratch)?)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    launch: Vec<Launch>,
    diagnostics: Vec<String>,
    executable: BTreeSet<String>,
    cargo_units: usize,
    cargo_boundary: bool,
    inventory: Blob,
    build_targets: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    test_programs: Vec<cargo::TestProgram>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nextest_workspace: Option<serde_json::Value>,
    omitted_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    manifest: Manifest,
    meta: Meta,
}

impl Document {
    fn observe(&self, request: &Request, plan: &mut Plan, generated_dirs: &[String]) -> Result<()> {
        let outputs = &self.manifest.outputs;
        ensure!(
            outputs.get(META) == Some(&Blob::of(&self.meta)?),
            "inventory mismatch"
        );
        ensure!(
            self.meta.cargo_units > 0
                && (request.op == "test" && !request.no_run) != self.meta.launch.is_empty(),
            "invalid target inventory"
        );
        ensure!(
            request.nextest == self.meta.nextest_workspace.is_some(),
            "nextest metadata mismatch"
        );
        if let Some(workspace) = &self.meta.nextest_workspace {
            ensure!(
                !self.meta.cargo_boundary,
                "unsupported runtime closure: build script"
            );
            nextest::summary(workspace, &self.meta.test_programs)?;
        }
        if request.no_run {
            cargo::validate_programs(&self.meta.test_programs, &self.meta.executable)?;
            ensure!(
                outputs.len() == self.meta.executable.len() + 1,
                "unexpected handoff payload"
            );
        } else {
            ensure!(
                self.meta.test_programs.is_empty(),
                "unexpected program inventory"
            );
        }
        if request.op == "build" {
            ensure!(outputs.len() > 1, "missing build output");
        }
        for path in outputs.keys() {
            ensure!(
                path == META
                    || path.starts_with("target/")
                    || generated_dirs
                        .iter()
                        .any(|d| path.starts_with(&format!("src/{d}/"))),
                "invalid output"
            );
        }
        for exe in &self.meta.executable {
            ensure!(outputs.contains_key(exe), "missing executable");
        }
        for item in &self.meta.launch {
            item.validate()?;
            ensure!(
                self.meta.executable.contains(&item.args[0][1..]),
                "test executable mismatch"
            );
        }
        // Check the document-specific contract before admitting the manifest.
        // Plan owns recipe, execution and named-output validation for all adapters.
        plan.observe(ACTION, Some(self.manifest.clone()))
    }
    // Read the installed pathname, not the producer or CAS pathname. The private
    // staging directory becomes the public destination by a single rename.
    fn verify_installed_programs(&self, root: &Path, io: &mut local::Io) -> Result<()> {
        for program in &self.meta.test_programs {
            let path = cargo::confined(root, &program.path)?;
            let mut file = File::open(path)?;
            ensure!(
                file.metadata()?.mode() & 0o7777 == 0o755,
                "wrong installed program mode"
            );
            io.transfer(
                &mut file,
                None,
                self.manifest
                    .outputs
                    .get(&program.path)
                    .context("unknown program")?,
            )?;
        }
        Ok(())
    }
    fn payloads(&self) -> impl Iterator<Item = (&String, &Blob)> {
        self.manifest
            .outputs
            .iter()
            .filter(|(k, _)| k.as_str() != META)
    }
    fn destinations(&self, scratch: &Path) -> BTreeMap<Blob, PathBuf> {
        self.payloads()
            .map(|(_, b)| (b.clone(), scratch.join(&b.hash)))
            .collect()
    }
    // Called only after a fully verified fetch into a new invocation-private objects directory.
    // No sandbox is running or sees that directory. A checkout/cache pathname is not such evidence.
    fn materialize(
        &self,
        work: &Path,
        cached: &BTreeMap<Blob, PathBuf>,
        epoch: u64,
    ) -> Result<local::Io> {
        let mut io = local::Io::default();
        let mut remaining = BTreeMap::new();
        for (_, blob) in self.payloads() {
            *remaining.entry(blob).or_insert(0usize) += 1;
        }
        for (name, blob) in self.payloads() {
            let dest = local::vacant(work, name)?;
            let count = remaining.get_mut(blob).context("missing object count")?;
            *count -= 1;
            local::place(
                cached.get(blob).context("missing verified object")?,
                &dest,
                blob,
                *count == 0,
                false,
                &mut io,
            )?;
            let mode = if self.meta.executable.contains(name) {
                0o755
            } else {
                0o644
            };
            policy::stamp(&dest, mode, epoch)?;
        }
        Ok(io)
    }
}

fn make_document(work: &Path, built: Built, recipe: Blob, execution: Blob) -> Result<Document> {
    let mut outputs = cargo::hash_outputs(work, &built.files)?;
    let mut executable = BTreeSet::new();
    for name in outputs.keys() {
        if work.join(name).metadata()?.mode() & 0o111 != 0 {
            executable.insert(name.clone());
        }
    }
    let mut build_targets = built.build_targets;
    build_targets.sort_by_cached_key(|row| row.to_string());
    let mut test_programs = built.test_programs;
    test_programs.sort_by(|a, b| a.path.cmp(&b.path));
    let meta = Meta {
        test_programs,
        nextest_workspace: built.nextest_workspace,
        build_targets,
        launch: built.launch,
        diagnostics: built.diagnostics,
        executable,
        cargo_units: built.cargo_units,
        cargo_boundary: built.cargo_boundary,
        inventory: Blob::of(&built.inventory)?,
        omitted_bytes: built.omitted_bytes,
    };
    outputs.insert(META.into(), Blob::of(&meta)?);
    Ok(Document {
        manifest: Manifest {
            recipe,
            execution,
            outputs,
        },
        meta,
    })
}

fn export(work: &Path, dest: &Path, document: &Document) -> Result<local::Io> {
    Ok(export_tree(work, dest, document, ExportMode::Copy)?.0)
}

enum ExportMode<'a> {
    Copy,
    ConsumePrivatePrograms,
    Retain(&'a Blob),
}

fn export_tree(
    work: &Path,
    dest: &Path,
    document: &Document,
    mode: ExportMode<'_>,
) -> Result<(local::Io, Option<String>)> {
    let retain = match mode {
        ExportMode::Retain(record) => Some(record),
        _ => None,
    };
    if matches!(mode, ExportMode::ConsumePrivatePrograms) {
        cargo::validate_programs(&document.meta.test_programs, &document.meta.executable)?;
    }
    ensure!(
        dest.is_absolute()
            && dest
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "destination must be a fresh absolute path"
    );
    let mut io = local::Io::default();
    let parent = dest.parent().context("bad export parent")?;
    ensure!(parent.canonicalize()? == parent, "export path alias");
    let tmp = tempfile::Builder::new()
        .prefix(".kiri-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    for (name, blob) in document.payloads() {
        let path = local::vacant(tmp.path(), name)?;
        let src = cargo::confined(work, name)?;
        // These private no-run programs are reopened and verified below, before publication.
        let consume = matches!(mode, ExportMode::ConsumePrivatePrograms)
            && document.meta.executable.contains(name);
        local::place(&src, &path, blob, consume, !consume, &mut io)?;
        let mode = if document.meta.executable.contains(name) {
            0o755
        } else {
            0o644
        };
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if retain.is_some() { mode & 0o500 } else { mode }),
        )?;
    }
    document.verify_installed_programs(tmp.path(), &mut io)?;
    if let Some(workspace) = &document.meta.nextest_workspace {
        nextest::install(tmp.path(), workspace, &document.meta.test_programs)?;
    }
    let inventory = serde_json::to_vec(document)?;
    if let Some(record) = retain {
        ensure!(
            Blob::bytes(&inventory) == *record,
            "noncanonical retained inventory"
        );
    }
    fs::write(tmp.path().join("inventory.json"), inventory)?;
    let receipt = retain
        .map(|record| warm::seal(tmp.path(), dest, record, document))
        .transpose()?;
    #[cfg(target_os = "linux")]
    publish::rename_new(tmp.path(), dest)?;
    #[cfg(not(target_os = "linux"))]
    bail!("Linux only");
    Ok((io, receipt))
}

// Read exactly the operator-authorized comparison object. No digest or endpoint
// is accepted from a build invocation, no payload is executed or exported.
async fn compare(start: Instant) -> Result<bool> {
    let policy = Policy::load()?;
    ensure!(!policy.writer(), "comparison requires reader");
    let b = policy
        .comparison
        .as_ref()
        .context("missing comparison pin")?;
    b.validate()?;
    let tmp = tempfile::tempdir_in("/var/tmp")?;
    let remote = policy.remote().await?;
    let begin = Instant::now();
    remote
        .fetch(&BTreeMap::from([(b.clone(), tmp.path().join("object"))]))
        .await?;
    let ms = begin.elapsed().as_millis();
    eprintln!(
        "KIRI {}",
        json!({"outcome":"comparison-only", "digest":b, "read_verify_ms":ms,
        "total_ms":start.elapsed().as_millis(), "storage":remote.stats()})
    );
    Ok(true)
}

async fn linux_run(start: Instant, args: &[String]) -> Result<bool> {
    if let Some(op @ ("enable" | "status" | "disable")) = args.first().map(String::as_str) {
        ensure!(
            args.len() == 1,
            "run cargo kiri {op} without arguments from the project root"
        );
        #[cfg(all(feature = "native-wrapper", target_os = "linux"))]
        {
            return project_config::run(op);
        }
        #[cfg(not(all(feature = "native-wrapper", target_os = "linux")))]
        bail!("`enable`, `status` and `disable` are not in this build of Kiri. They need the experimental `native-wrapper` Cargo feature.");
    }
    if args.first().is_some_and(|s| s == "sdk") {
        return sdk::run(&args[1..]);
    }
    if args == ["compare"] {
        return compare(start).await;
    }
    let (explain, mut req) = explain::parse(args.to_vec())?;
    let policy = Policy::load()?;
    if req.op == "test" {
        if let Some(cache) = &policy.test_cache {
            ensure!(
                !req.control,
                "test cache requires isolated harness launch, not Cargo control"
            );
            cache.verify(Path::new(policy::SDK))?;
        }
    }
    if let Some(output) = &req.warm {
        output.check(&policy.source)?;
    }
    let tmp = tempfile::Builder::new()
        .prefix("kiri-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/var/tmp")?;
    let work = tmp.path();
    let source = policy::snapshot(&policy, work, &req).await?;
    req.git = vendor::load(work, &req.cwd, Path::new(policy::SDK), req.units)?;
    let build_contract = cargo::scripts(work)?;
    let bwrap = Blob::read(File::open("/usr/bin/bwrap")?)?;
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")?;
    prepared_run(
        Invocation {
            start,
            explain,
            policy: &policy,
            work,
            req: &req,
        },
        Prepared {
            source,
            build_contract,
            bwrap,
            kernel,
        },
        || policy.remote(),
        Launch::run,
    )
    .await
}

struct Prepared {
    source: policy::Inventory,
    build_contract: Blob,
    bwrap: Blob,
    kernel: String,
}

impl Prepared {
    fn plan(&self, policy: &Policy, req: &Request) -> Result<Plan> {
        let platform = Blob::of(&(
            "kiri-cargo-v2",
            &policy.scope,
            &policy.sdk_sha256,
            &policy.commit,
            policy.epoch,
            policy.jobs,
            &policy.generated_dirs,
            &policy.commit_env,
            &self.kernel,
            &self.bwrap,
            &self.build_contract,
        ))?;
        let input = Blob::of(&(&platform, &self.source, req))?;
        let graph = Graph::from([(
            ACTION.into(),
            Action {
                inputs: input,
                deps: vec![],
            },
        )]);
        Plan::new(graph, vec![Need::new(ACTION, META)])
    }
}

struct Invocation<'a> {
    start: Instant,
    explain: bool,
    policy: &'a Policy,
    work: &'a Path,
    req: &'a Request,
}

async fn prepared_run(
    Invocation {
        start,
        explain,
        policy,
        work,
        req,
    }: Invocation<'_>,
    prepared: Prepared,
    connect: impl AsyncFnOnce() -> Result<Remote>,
    mut run_harness: impl AsyncFnMut(&Launch, &Policy, &Path, &Request) -> Result<bool>,
) -> Result<bool> {
    let mut plan = prepared.plan(policy, req)?;
    let Prepared {
        source,
        build_contract,
        bwrap,
        kernel,
    } = prepared;
    #[cfg(feature = "offline-proof")]
    let contract = if req.op == "build" {
        let files: Vec<_> = source
            .iter()
            .filter(|(_, (mode, _))| *mode != 0o40755)
            .map(|(name, (mode, b))| (name, mode, b.size, &b.hash))
            .collect();
        Some(
            json!({"commit":policy.commit,"epoch":policy.epoch,"sdk":policy.sdk_sha256,
            "source":Blob::of(&files)?.hash,"jobs":policy.jobs,"cwd":req.cwd,"op":req.op,
            "flags":req.flags,"generated_dirs":policy.generated_dirs,"commit_env":policy.commit_env}),
        )
    } else {
        None
    };
    #[cfg(not(feature = "offline-proof"))]
    let contract: Option<serde_json::Value> = None;
    let recipe = plan.recipe(ACTION).clone();
    let prep_ms = start.elapsed().as_millis();
    if req.control {
        if explain {
            eprintln!("Kiri: control requested; bypassing the result cache.");
        }
        ensure!(policy.writer(), "reader refuses control compilation");
        let built = cargo::compile(policy, work, req).await?;
        let units = built.cargo_units;
        let inventory = Blob::of(&built.inventory)?;
        let passed = !built.control_failed;
        let compiles = built.compiles;
        let probes = built.probes;
        if let Some(dest) = req.output.as_ref() {
            let doc = make_document(work, built, recipe.clone(), recipe.clone())?;
            export(work, dest, &doc)?;
        }
        eprintln!(
            "KIRI {}",
            json!({"outcome":"uncached-cargo", "compiles":compiles, "probes":probes,
            "cargo_units":units, "inventory":inventory, "recipe":recipe, "passed":passed, "prep_ms":prep_ms, "total_ms":start.elapsed().as_millis()})
        );
        return Ok(passed);
    }
    let remote = connect().await?;
    let lookup = Instant::now();
    let hit = remote.lookup(&recipe).await?;
    let lookup_ms = lookup.elapsed().as_millis();
    if explain {
        eprintln!(
            "Kiri: {} Preparation: {prep_ms} ms; lookup: {lookup_ms} ms.",
            explain::decision(hit.is_some(), policy.writer(), req.units)
        );
    }
    let manifest_file = work.join("metadata");
    let objects = work.join("objects");
    fs::create_dir(&objects)?;
    let mut leaf_hits = 0;
    let mut unit_reads = 0;
    let mut unit_bytes = 0;
    let mut materialize_io = local::Io::default();
    let mut warm_io = None;
    let (doc, record, compiles, probes) = if let Some(ref digest) = hit {
        let doc: Document =
            serde_json::from_slice(&record(&remote, digest, &manifest_file).await?)?;
        doc.observe(req, &mut plan, &policy.generated_dirs)?;
        ensure!(plan.ready(1)?.is_empty(), "unexpected work on hit");
        for message in &doc.meta.diagnostics {
            eprint!("{message}");
        }
        if let Some(warm::Output::Reuse(path, token)) = &req.warm {
            let mut stats = warm::Stats::default();
            if let Err(e) = warm::reuse(
                path,
                token,
                digest,
                &doc,
                (req.op == "test").then_some(work),
                policy.epoch,
                &mut stats,
            ) {
                eprintln!(
                    "KIRI_WARM {}",
                    json!({"outcome":"refused", "warm_io":stats, "storage":remote.stats()})
                );
                return Err(e);
            }
            warm_io = Some(stats);
        } else {
            let files = doc.destinations(&objects);
            remote.fetch(&files).await?;
            materialize_io = doc.materialize(work, &files, policy.epoch)?;
        }
        (doc, digest.clone(), 0, 0)
    } else {
        ensure!(policy.writer(), "reader-cache-miss");
        ensure!(
            !matches!(&req.warm, Some(warm::Output::Reuse(..))),
            "retained output needs a current AC hit"
        );
        plan.observe(ACTION, None)?;
        let Some(Work::Build(_, execution)) = plan.ready(1)?.pop() else {
            bail!("expected Cargo work")
        };
        let built = if req.units {
            // Keep the final action revision-specific. Only share compiler work
            // across commits when the stamp is not exposed to the compiler.
            let unit_platform = Blob::of(&(
                "kiri/unit-platform/2",
                &policy.scope,
                &policy.sdk_sha256,
                policy.commit_env.as_ref().map(|key| (key, &policy.commit)),
                policy.epoch,
                policy.jobs,
                &policy.generated_dirs,
                &kernel,
                &bwrap,
                &build_contract,
            ))?;
            units::build(&remote, policy, work, req, &source, &unit_platform).await?
        } else if leaves::enabled(policy, req) {
            let realm = Blob::of(&(
                "kiri/ordinary-leaf/1",
                &policy.scope,
                &policy.sdk_sha256,
                policy.commit_env.as_ref().map(|k| (k, &policy.commit)),
                policy.epoch,
                policy.jobs,
                &kernel,
                &bwrap,
                &build_contract,
                &req,
            ))?;
            leaves::build(&remote, policy, work, req, &realm, &source, explain).await?
        } else {
            if req.op == "build" && req.flags == ["--workspace", "--tests", "--profile", "smol"] {
                eprintln!(
                    "KIRI_LEAVES {}",
                    json!({"outcome":"whole-cargo", "git":req.git.is_some(), "generated_dirs":!policy.generated_dirs.is_empty(), "subdir":req.cwd != "/src", "restored":0})
                );
            }
            cargo::compile(policy, work, req).await?
        };
        leaf_hits = built.leaf_hits;
        unit_reads = built.unit_reads;
        unit_bytes = built.unit_bytes;
        let compiles = built.compiles;
        let probes = built.probes;
        let doc = make_document(work, built, recipe.clone(), execution)?;
        doc.observe(req, &mut plan, &policy.generated_dirs)?;
        let mut files: BTreeMap<_, _> = doc
            .payloads()
            .map(|(n, b)| (b.clone(), work.join(n)))
            .collect();
        let bytes = serde_json::to_vec(&doc)?;
        ensure!(bytes.len() <= 96 << 20, "metadata too large");
        let digest = Blob::bytes(&bytes);
        fs::write(&manifest_file, bytes)?;
        files.insert(digest.clone(), manifest_file.clone());
        remote
            .publish_files(&recipe, &digest, files, &objects)
            .await?;
        // Hide unexported intermediates and dirty temp files even on a miss.
        fs::rename(work.join("target"), work.join("cold"))?;
        fs::create_dir(work.join("target"))?;
        for (name, blob) in doc
            .payloads()
            .filter(|(name, _)| name.starts_with("target/"))
        {
            let dest = local::vacant(work, name)?;
            local::place(
                &work.join("cold").join(&name[7..]),
                &dest,
                blob,
                true,
                false,
                &mut materialize_io,
            )?;
        }
        fs::rename(work.join("tmp"), work.join("cold-tmp"))?;
        for sub in ["tmp", "tmp/home", "tmp/cargo"] {
            fs::create_dir(work.join(sub))?;
        }
        (doc, digest, compiles, probes)
    };
    let usable_ms = start.elapsed().as_millis();
    if explain {
        let materialized: u64 = doc.destinations(&objects).keys().map(|b| b.size).sum();
        eprintln!("Kiri: outputs ready at {usable_ms} ms; {materialized} unique payload bytes, {compiles} compiler invocations, {unit_reads} unit reads.");
    }
    let mut launched = 0;
    let mut success = true;
    for launch in &doc.meta.launch {
        launched += 1;
        if !run_harness(launch, policy, work, req).await? {
            success = false;
            if !req.no_fail_fast {
                break;
            }
        }
    }
    let (export_io, receipt) = if let Some(warm::Output::Create(dest)) = &req.warm {
        let (io, token) = export_tree(work, dest, &doc, ExportMode::Retain(&record))?;
        (Some(io), token)
    } else {
        (
            req.output
                .as_ref()
                .map(|dest| {
                    if req.no_run && hit.is_some() && !policy.writer() {
                        export_tree(work, dest, &doc, ExportMode::ConsumePrivatePrograms)
                            .map(|(io, _)| io)
                    } else {
                        export(work, dest, &doc)
                    }
                })
                .transpose()?,
            None,
        )
    };
    if explain {
        eprintln!(
            "Kiri: {launched} fresh harness launches; success={success}; elapsed {} ms.",
            start.elapsed().as_millis()
        );
    }
    let payloads = doc.destinations(&objects);
    let requested: u64 = payloads.keys().map(|b| b.size).sum();
    eprintln!(
        "KIRI {}",
        json!({"outcome":if hit.is_some() {"hit"} else {"published"},
        "contract":contract, "role":policy.role, "payload_objects":payloads.len(), "recipe":recipe, "manifest":record, "compiles":compiles, "probes":probes,
        "cargo_boundary":doc.meta.cargo_boundary, "cargo_units":doc.meta.cargo_units, "inventory":doc.meta.inventory,
        "harnesses":doc.meta.launch.len(), "launched":launched,
        "passed":(!req.no_run).then_some(success), "prep_ms":prep_ms, "lookup_ms":lookup_ms, "usable_ms":usable_ms,
        "total_ms":start.elapsed().as_millis(), "payload_bytes":requested,
        "requested_bytes":if hit.is_some() && warm_io.is_none() { requested } else { 0 }, "manifest_bytes":record.size,
        "retain_receipt":receipt, "warm_io":warm_io,
        "leaf_hits":leaf_hits,"unit_reads":unit_reads,"unit_bytes":unit_bytes, "omitted_logical_bytes":doc.meta.omitted_bytes,
        "materialize_io":materialize_io, "export_io":export_io, "storage":remote.stats()})
    );
    Ok(success)
}

#[cfg(all(test, not(feature = "offline-proof")))]
mod reader_eviction_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_inventory_requires_exact_named_executables() -> Result<()> {
        let row = cargo::TestProgram {
            package_id: "example 1.0".into(),
            name: "integration".into(),
            kind: vec!["test".into()],
            path: "target/debug/deps/integration".into(),
            test: true,
        };
        let paths = BTreeSet::from([row.path.clone()]);
        assert!(cargo::validate_programs(std::slice::from_ref(&row), &paths).is_ok());
        assert!(cargo::validate_programs(&[row.clone(), row.clone()], &paths).is_err());
        assert!(cargo::validate_programs(&[], &paths).is_err());
        assert!(cargo::validate_programs(&[row], &BTreeSet::new()).is_err());
        Ok(())
    }

    #[test]
    fn final_manifest_binds_execution_inventory_and_output_scope() -> Result<()> {
        let request = Request::parse(vec!["check".into()])?;
        let graph = Graph::from([(
            ACTION.into(),
            Action {
                inputs: Blob::bytes(b"test input"),
                deps: vec![],
            },
        )]);
        let mut plan = Plan::new(graph, vec![Need::new(ACTION, META)])?;
        let recipe = plan.recipe(ACTION).clone();
        let execution = plan.execution(ACTION)?.context("expected leaf execution")?;
        let tmp = tempfile::tempdir()?;
        let built = Built {
            cargo_units: 1,
            ..Built::default()
        };
        let mut doc = make_document(tmp.path(), built, recipe.clone(), execution.clone())?;
        doc.manifest.execution = Blob::bytes(b"different inputs");
        assert!(doc.observe(&request, &mut plan, &[]).is_err());
        doc.manifest.execution = execution;
        doc.meta.diagnostics.push("switched".into());
        assert!(doc.observe(&request, &mut plan, &[]).is_err());
        doc.meta.diagnostics.clear();
        for path in [
            "/absolute",
            "target/../redirect",
            "src/Cargo.toml",
            "target//ambiguous",
        ] {
            doc.manifest
                .outputs
                .insert(path.to_string(), Blob::bytes(b"unexpected"));
            assert!(doc.observe(&request, &mut plan, &[]).is_err());
            doc.manifest.outputs.remove(path);
        }
        doc.observe(&request, &mut plan, &[])?;
        assert!(plan.ready(1)?.is_empty());
        Ok(())
    }
}
