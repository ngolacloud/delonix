//! `VMfile` — a declarative recipe for building a bootable qcow2 VM image.
//!
//! Same shape as a `Dockerfile`/`Delonixfile` on purpose, because the shape is
//! the whole value: anyone who has written one can read this. What it is NOT is
//! the same *mechanism* — a container image is layers of a filesystem, a VM
//! image is a disk that has to boot, so the verbs differ where the substrate
//! differs:
//!
//! * `FROM` names a **bootable disk**, not an OCI filesystem — `ubuntu:24.04`,
//!   an absolute URL, or a VM image already in the local store. A distro
//!   reference resolves to the base DELONIX publishes for it
//!   (`delonix-vm-base:ubuntu-24.04`, local copy first, then ghcr) and falls
//!   back to the distro's own published qcow2 when the project has none.
//!   Either way it is checksum-verified, never taken on trust.
//! * There is no `CMD`/`ENTRYPOINT`: a VM boots an init, it does not run a
//!   process. `CLOUDINIT` is the equivalent — it is how a cloud image is told
//!   what to be.
//! * `SIZE` exists because a disk has one and a layer does not.
//!
//! **Multi-stage means something narrower here, and saying so matters.** In a
//! container build, a stage is a throwaway filesystem you copy artefacts out
//! of. Here a stage is a whole bootable disk, so `COPY --from=<stage>` extracts
//! files from that disk (`virt-copy-out`) and injects them into the next. That
//! covers the case people actually want — compile in a fat image, ship a thin
//! one — and nothing else. A stage is not a cache layer and does not become an
//! image unless it is the last one.

use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};

use super::vmfile_bootstrap::{self as bootstrap, Bootstrap};
use super::vmfile_kernel::{self as kernel, BootSpec, KernelSpec};
use super::vmfile_slim::{self as slim, Autostart, Removal, Slim};

/// The file names a build looks for in a context, in the order `vm image
/// init` prefers them. `Vmfile` is what the scaffold writes; `VMfile` is the
/// spelling every recipe before it used, and stays valid.
pub(crate) const VMFILE_NAMES: &[&str] = &["Vmfile", "VMfile"];

/// Every instruction `parse` accepts, in the order the refusal lists them.
///
/// The one list three things must agree with: the parser's `match`, its
/// refusal message, and the editor grammars under `editors/` (vim and VS
/// Code). The parser fails closed on any other word, so a grammar that
/// highlights more would promise a build that cannot happen, and one that
/// highlights less hides a valid line — `editor_grammars_know_exactly_the_instructions`
/// holds the grammars to this list.
pub(crate) const INSTRUCTIONS: &[&str] = &[
    "FROM",
    "RUN",
    "COPY",
    "ENV",
    "USER",
    "PASSWORD",
    "ROOTPASSWORD",
    "CLOUDINIT",
    "SSHKEY",
    "SIZE",
    "HOSTNAME",
    "VCPUS",
    "MEMORY",
    "HYPERVISOR",
    "LABEL",
    "SLIM",
    "INSTALL",
    "REMOVE",
    "AUTOSTART",
    "BUDGET",
    "KERNEL",
    "INITRD",
    "BOOT",
    "BOOTSTRAP",
    "WORKDIR",
];

/// Finds the recipe in `dir` under either spelling.
///
/// **Both at once is an error, not a choice.** On a case-sensitive filesystem
/// they are two files, and picking one by a precedence rule would build a
/// recipe the author may not be looking at. On a case-insensitive one both
/// names resolve to the same file, which is not ambiguous — hence the inode
/// comparison rather than a name comparison.
pub(crate) fn find_vmfile(dir: &Path) -> Result<Option<PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    let found: Vec<(PathBuf, std::fs::Metadata)> = VMFILE_NAMES
        .iter()
        .map(|n| dir.join(n))
        .filter_map(|p| {
            std::fs::metadata(&p)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| (p, m))
        })
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [(p, _)] => Ok(Some(p.clone())),
        [(a, ma), (b, mb), ..] => {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                Ok(Some(a.clone()))
            } else {
                Err(Error::Invalid(super::po::tf(
                    "both {a} and {b} exist — keep one (or pass -f to choose)",
                    &[
                        ("a", &a.display().to_string()),
                        ("b", &b.display().to_string()),
                    ],
                )))
            }
        }
    }
}

/// One build step of a stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// `RUN <shell>` — executed inside the guest, offline.
    Run(String),
    /// `COPY <src> <dst>` — from the build context into the guest.
    Copy { src: String, dst: String },
    /// `COPY --from=<stage> <src> <dst>` — out of a previously built stage.
    CopyFrom {
        stage: String,
        src: String,
        dst: String,
    },
    /// `ENV KEY=value` — appended to `/etc/environment`, so it survives a
    /// reboot and applies to every login. A container's `ENV` lives in the
    /// image config, which a VM has no equivalent of.
    Env { key: String, value: String },
    /// `USER <name>[:<group>]` — creates the account (with a home and a shell).
    User(String),
    /// `PASSWORD <user>:<password>`.
    Password { user: String, password: String },
    /// `ROOTPASSWORD <password>`.
    RootPassword(String),
    /// `CLOUDINIT <path>` — user-data baked in as the image's default.
    CloudInit(String),
    /// `SSHKEY <user> <path-or-literal>` — authorized_keys for that user.
    SshKey { user: String, key: String },
    /// `INSTALL <pkg>…` — through the guest's package manager, under the
    /// stage's `SLIM` rules. Needs `--network`.
    Install(Vec<String>),
    /// `REMOVE --packages= --paths= --services=` — positional, like any step.
    Remove(Removal),
    /// `KERNEL <package> [--purge-others]` — the kernel the image boots
    /// (ADR-0103). Needs `--network`; at most one per stage.
    Kernel(KernelSpec),
    /// `INITRD --modules=<list>` — that kernel's initrd, with exactly those
    /// drivers. After `KERNEL` when the stage has one; at most one per stage.
    Initrd(Vec<String>),
    /// `WORKDIR <dir>` — only in a container stage (`FROM --container`), where
    /// it is the working directory of the `RUN`s and `COPY`s after it, as in a
    /// Dockerfile. A VM has no such thing: there, `RUN cd <dir> && …`.
    Workdir(String),
}

/// A stage: one base image plus the steps applied to it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Stage {
    /// `AS <name>`, when given.
    pub(crate) name: Option<String>,
    /// The `FROM` reference, unresolved.
    pub(crate) from: String,
    pub(crate) steps: Vec<Step>,
    /// `SIZE <n>G` — grow the disk before anything else runs. Growing after a
    /// `RUN` that filled it is too late, which is why it is a stage property
    /// and not a step.
    pub(crate) size: Option<String>,
    /// `HOSTNAME <name>`.
    pub(crate) hostname: Option<String>,
    /// `SLIM` — applied before every step of the stage, which is why the
    /// parser refuses it after one: it decides what the package manager may
    /// install, so it has to be in place before anything is installed.
    pub(crate) slim: Option<Slim>,
    /// `AUTOSTART` lines, accumulated and applied at the END of the stage.
    pub(crate) autostart: Autostart,
    /// `BOOTSTRAP` — only in a `FROM scratch` stage, before every step: the
    /// stage's disk is built from packages, not copied from a base (ADR-0110).
    pub(crate) bootstrap: Option<Bootstrap>,
    /// `FROM --container <image> AS <name>` (ADR-0113 P2): the stage is a
    /// container, built as `delonix build` builds a Dockerfile's stage, and
    /// what a later stage takes out of it with `COPY --from=<name>` is all it
    /// is for. It never becomes a disk.
    pub(crate) container: bool,
}

/// The flag that makes a `FROM` a container stage. A plain `FROM ubuntu:24.04`
/// already means a VM disk, so the recipe has to say it.
pub(crate) const CONTAINER_FLAG: &str = "--container";

/// What a container stage takes: the lines that mean the same thing in a
/// container as in a Dockerfile.
const CONTAINER_INSTRUCTIONS: &[&str] = &["FROM", "RUN", "COPY", "ENV", "USER", "WORKDIR"];

/// The `FROM` of a stage that starts from an empty disk (ADR-0110). A local
/// image cannot be called this: the word means "nothing inherited".
pub(crate) const SCRATCH: &str = "scratch";

/// A parsed `VMfile`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct VmFile {
    /// Every stage in order; the LAST one produces the image.
    pub(crate) stages: Vec<Stage>,
    /// `VCPUS`/`MEMORY` — defaults recorded in the image's metadata so
    /// `vm create` from it needs no flags. They describe the image's intent,
    /// not a hard limit.
    pub(crate) vcpus: Option<u32>,
    pub(crate) memory: Option<String>,
    /// `HYPERVISOR <cloud-hypervisor|libvirt>` — which backend `vm create`
    /// should prefer for images built from this recipe, canonicalized at
    /// parse time (`delonix_vm::valid_backend_name`). Same spirit as
    /// `vcpus`/`memory`: a recorded intent, not a hard requirement — an
    /// explicit `--backend`/`DELONIX_VM_BACKEND`/persisted default at `vm
    /// create` time still wins (see `delonix_vm::create_with`'s precedence).
    pub(crate) backend: Option<String>,
    /// `LABEL k=v`.
    pub(crate) labels: Vec<(String, String)>,
    /// `BUDGET <n>[K|M|G]`, in bytes — the most the final image's root
    /// filesystem may use. Checked after the last stage, before compression.
    pub(crate) budget: Option<u64>,
    /// Reset the image's per-instance identity at the end of the final stage
    /// (`/etc/machine-id` emptied, SSH host keys removed). `parse` sets it: a
    /// `Vmfile` has no `cleanup:` of its own. A `vm.yaml` leaves it off, because
    /// its `cleanup:` already does this — and honours `machine_id: false`, which
    /// an unconditional reset here would silently override.
    pub(crate) reset_identity: bool,
    /// `BOOT firmware|direct` (ADR-0103). `None` is firmware, as always.
    pub(crate) boot: Option<BootSpec>,
}

impl VmFile {
    /// The stage that produces the image.
    pub(crate) fn final_stage(&self) -> &Stage {
        self.stages.last().expect("parse guarantees >= 1 stage")
    }
}

/// Splits a line into instruction and argument, honouring `\` continuations
/// and `#` comments. Returns the logical lines.
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut acc = String::new();
    let mut start = 0usize;
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        // A comment is only a comment on its OWN line. Stripping from a `#`
        // anywhere would mutilate `RUN sed -i 's/#foo/bar/' x`, which is
        // ordinary shell and not a comment at all.
        if acc.is_empty() && (line.is_empty() || line.starts_with('#')) {
            continue;
        }
        if acc.is_empty() {
            start = i + 1;
        }
        if let Some(cont) = line.strip_suffix('\\') {
            acc.push_str(cont.trim_end());
            acc.push(' ');
            continue;
        }
        acc.push_str(line);
        out.push((start, std::mem::take(&mut acc)));
    }
    if !acc.is_empty() {
        out.push((start, acc));
    }
    out
}

fn err(line: usize, msg: &str) -> Error {
    Error::Invalid(format!("VMfile:{line}: {msg}"))
}

/// Parses a `VMfile`.
///
/// **Fail-closed on anything it does not understand.** An unknown instruction
/// is an error, not a skipped line: a recipe half-applied produces an image
/// that boots and is missing something, which is discovered much later and far
/// from here. Same rule the seccomp profile parser follows.
pub(crate) fn parse(text: &str) -> Result<VmFile> {
    let mut vf = VmFile {
        reset_identity: true,
        ..VmFile::default()
    };
    let mut cur: Option<Stage> = None;
    // Where a `KERNEL --file=` was declared: (line, stage index).
    let mut file_kernel_at: Option<(usize, usize)> = None;
    // Where a `FROM scratch` was declared: (line, stage index).
    let mut scratch_at: Option<(usize, usize)> = None;

    for (ln, line) in logical_lines(text) {
        let (kw, rest) = match line.split_once(char::is_whitespace) {
            Some((k, r)) => (k.to_ascii_uppercase(), r.trim().to_string()),
            None => (line.to_ascii_uppercase(), String::new()),
        };
        if kw != "FROM" && cur.is_none() {
            return Err(err(ln, &format!("{kw} before any FROM")));
        }
        let in_container = cur.as_ref().is_some_and(|s| s.container);
        if in_container
            && !CONTAINER_INSTRUCTIONS.contains(&kw.as_str())
            && INSTRUCTIONS.contains(&kw.as_str())
        {
            return Err(err(
                ln,
                &format!(
                    "{kw} has no meaning in a container stage (FROM --container) — it takes {}; the VM's lines go in the stage that becomes the disk",
                    CONTAINER_INSTRUCTIONS[1..].join(", ")
                ),
            ));
        }
        match kw.as_str() {
            "FROM" => {
                if rest.is_empty() {
                    return Err(err(ln, "FROM needs an image (see `delonix vm init`)"));
                }
                if let Some(s) = cur.take() {
                    vf.stages.push(s);
                }
                let (container, rest) = match rest.strip_prefix(CONTAINER_FLAG) {
                    Some(r) if r.is_empty() || r.starts_with(char::is_whitespace) => {
                        (true, r.trim().to_string())
                    }
                    _ => (false, rest),
                };
                if container && rest.is_empty() {
                    return Err(err(
                        ln,
                        "FROM --container needs an image, such as docker.io/library/golang:1.23",
                    ));
                }
                let (from, name) = match rest.split_once(" AS ") {
                    Some((f, n)) => (f.trim().to_string(), Some(n.trim().to_string())),
                    None => match rest.to_ascii_uppercase().split_once(" AS ") {
                        // `as` in lower case is ordinary in a Dockerfile and
                        // refusing it would be pedantry.
                        Some(_) => {
                            let idx = rest.to_ascii_uppercase().find(" AS ").unwrap_or(0);
                            (
                                rest[..idx].trim().to_string(),
                                Some(rest[idx + 4..].trim().to_string()),
                            )
                        }
                        None => (rest.clone(), None),
                    },
                };
                if container {
                    check_container_from(&vf, &from, name.as_deref()).map_err(|m| err(ln, &m))?;
                } else if vf
                    .stages
                    .iter()
                    .any(|s| s.container && s.name.as_deref() == Some(from.as_str()))
                {
                    return Err(err(
                        ln,
                        &format!(
                            "FROM {from}: '{from}' is a container stage, and a VM stage starts from a disk — take files out of it with COPY --from={from}"
                        ),
                    ));
                }
                if from == SCRATCH {
                    scratch_at = Some((ln, vf.stages.len()));
                }
                cur = Some(Stage {
                    name,
                    from,
                    container,
                    ..Stage::default()
                });
            }
            "BOOTSTRAP" => {
                let b = bootstrap::parse_bootstrap(&rest).map_err(|m| err(ln, &m))?;
                let st = cur.as_mut().unwrap();
                if st.from != SCRATCH {
                    return Err(err(
                        ln,
                        "BOOTSTRAP builds a disk from nothing, so it needs FROM scratch — a stage FROM an image already has one",
                    ));
                }
                if st.bootstrap.is_some() {
                    return Err(err(ln, "BOOTSTRAP given twice in the same stage"));
                }
                if !st.steps.is_empty() {
                    return Err(err(
                        ln,
                        "BOOTSTRAP must come before every step of its stage — the steps run on the disk it builds",
                    ));
                }
                st.bootstrap = Some(b);
            }
            "SLIM" => {
                let st = cur.as_mut().unwrap();
                if st.slim.is_some() {
                    return Err(err(
                        ln,
                        "SLIM given twice in the same stage — put all its flags on one line",
                    ));
                }
                if !st.steps.is_empty() {
                    // Rules for the package manager that arrive after a step
                    // would leave whatever that step installed un-slimmed, and
                    // the recipe would read as if it were not.
                    return Err(err(
                        ln,
                        "SLIM must come before every other step of its stage (right after FROM/SIZE/HOSTNAME)",
                    ));
                }
                st.slim = Some(slim::parse_slim(&rest).map_err(|m| err(ln, &m))?);
            }
            "INSTALL" => {
                let pkgs = slim::parse_install(&rest).map_err(|m| err(ln, &m))?;
                cur.as_mut().unwrap().steps.push(Step::Install(pkgs));
            }
            "REMOVE" => {
                let r = slim::parse_remove(&rest).map_err(|m| err(ln, &m))?;
                let st = cur.as_mut().unwrap();
                slim::check_stage(&st.autostart, &[&r]).map_err(|m| err(ln, &m))?;
                st.steps.push(Step::Remove(r));
            }
            "AUTOSTART" => {
                let st = cur.as_mut().unwrap();
                slim::parse_autostart(&rest, &mut st.autostart).map_err(|m| err(ln, &m))?;
                let removals: Vec<&Removal> = st
                    .steps
                    .iter()
                    .filter_map(|s| match s {
                        Step::Remove(r) => Some(r),
                        _ => None,
                    })
                    .collect();
                slim::check_stage(&st.autostart, &removals).map_err(|m| err(ln, &m))?;
            }
            "BUDGET" => vf.budget = Some(slim::parse_budget(&rest).map_err(|m| err(ln, &m))?),
            "BOOT" => {
                if vf.boot.is_some() {
                    return Err(err(ln, "BOOT given twice — an image boots one way"));
                }
                vf.boot = Some(kernel::parse_boot(&rest).map_err(|m| err(ln, &m))?);
            }
            "KERNEL" => {
                let k = kernel::parse_kernel(&rest).map_err(|m| err(ln, &m))?;
                let st = cur.as_mut().unwrap();
                if st.steps.iter().any(|s| matches!(s, Step::Kernel(_))) {
                    return Err(err(
                        ln,
                        "KERNEL given twice in the same stage — an image boots one kernel",
                    ));
                }
                if st.steps.iter().any(|s| matches!(s, Step::Initrd(_))) {
                    // The initrd would have been built for the kernel this replaces.
                    return Err(err(ln, "KERNEL after INITRD — put INITRD after KERNEL, so the initrd is built for the new kernel"));
                }
                if k.file().is_some() {
                    file_kernel_at = Some((ln, vf.stages.len()));
                }
                st.steps.push(Step::Kernel(k));
            }
            "INITRD" => {
                let m = kernel::parse_initrd(&rest).map_err(|m| err(ln, &m))?;
                let st = cur.as_mut().unwrap();
                if st.steps.iter().any(|s| matches!(s, Step::Initrd(_))) {
                    return Err(err(
                        ln,
                        "INITRD given twice in the same stage — put the whole module list in one",
                    ));
                }
                if st
                    .steps
                    .iter()
                    .any(|s| matches!(s, Step::Kernel(k) if k.file().is_some()))
                {
                    return Err(err(
                        ln,
                        "INITRD after KERNEL --file= — a kernel from a file boots with no initrd: \
                         the drivers to reach the root disk must be built into it",
                    ));
                }
                st.steps.push(Step::Initrd(m));
            }
            "RUN" => cur.as_mut().unwrap().steps.push(Step::Run(rest)),
            "COPY" => {
                let step = parse_copy(&rest).map_err(|m| err(ln, &m))?;
                if let Step::CopyFrom { stage, .. } = &step {
                    let known = vf
                        .stages
                        .iter()
                        .any(|s| s.name.as_deref() == Some(stage.as_str()));
                    if !known {
                        // Naming a stage that does not exist YET (or at all) is
                        // a typo that would otherwise surface as an empty copy.
                        return Err(err(ln, &format!("no earlier stage named '{stage}'")));
                    }
                    if in_container {
                        return Err(err(
                            ln,
                            "COPY --from inside a container stage is not supported yet — compile in one container stage and copy into the VM's stage",
                        ));
                    }
                }
                cur.as_mut().unwrap().steps.push(step);
            }
            "ENV" => {
                let (k, v) = rest
                    .split_once('=')
                    .ok_or_else(|| err(ln, "ENV needs KEY=value"))?;
                cur.as_mut().unwrap().steps.push(Step::Env {
                    key: k.trim().to_string(),
                    value: v.trim().to_string(),
                });
            }
            "USER" => cur.as_mut().unwrap().steps.push(Step::User(rest)),
            "WORKDIR" => {
                if !in_container {
                    return Err(err(
                        ln,
                        "WORKDIR is only for a container stage (FROM --container) — in a VM stage, RUN cd <dir> && …",
                    ));
                }
                if rest.is_empty() {
                    return Err(err(ln, "WORKDIR needs a directory"));
                }
                cur.as_mut().unwrap().steps.push(Step::Workdir(rest));
            }
            "PASSWORD" => {
                let (u, p) = rest
                    .split_once(':')
                    .ok_or_else(|| err(ln, "PASSWORD needs <user>:<password>"))?;
                cur.as_mut().unwrap().steps.push(Step::Password {
                    user: u.trim().to_string(),
                    password: p.trim().to_string(),
                });
            }
            "ROOTPASSWORD" => cur.as_mut().unwrap().steps.push(Step::RootPassword(rest)),
            "CLOUDINIT" => cur.as_mut().unwrap().steps.push(Step::CloudInit(rest)),
            "SSHKEY" => {
                let (u, k) = rest
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| err(ln, "SSHKEY needs <user> <path-or-key>"))?;
                cur.as_mut().unwrap().steps.push(Step::SshKey {
                    user: u.trim().to_string(),
                    key: k.trim().to_string(),
                });
            }
            "SIZE" => cur.as_mut().unwrap().size = Some(rest),
            "HOSTNAME" => cur.as_mut().unwrap().hostname = Some(rest),
            "VCPUS" => {
                vf.vcpus = Some(
                    rest.parse()
                        .map_err(|_| err(ln, "VCPUS needs a whole number"))?,
                )
            }
            "MEMORY" => vf.memory = Some(rest),
            "HYPERVISOR" => {
                vf.backend = Some(
                    delonix_vm::valid_backend_name(&rest)
                        .map_err(|e| err(ln, &e.to_string()))?
                        .to_string(),
                )
            }
            "LABEL" => {
                let (k, v) = rest
                    .split_once('=')
                    .ok_or_else(|| err(ln, "LABEL needs key=value"))?;
                vf.labels.push((k.trim().to_string(), v.trim().to_string()));
            }
            other => {
                return Err(err(
                    ln,
                    &format!(
                        "unknown instruction '{other}' — supported: {}",
                        INSTRUCTIONS.join(" ")
                    ),
                ))
            }
        }
    }
    if let Some(s) = cur.take() {
        vf.stages.push(s);
    }
    if vf.stages.is_empty() {
        return Err(Error::Invalid(
            "VMfile has no FROM — nothing to build".to_string(),
        ));
    }
    if vf.final_stage().container {
        return Err(Error::Invalid(
            "the last stage is FROM --container, and a container is not a disk — end the recipe with the stage that becomes the VM image, and COPY --from the container into it".to_string(),
        ));
    }
    if let Some((ln, stage)) = file_kernel_at {
        // The file is booted beside the FINAL disk; in any other stage it
        // would be read and then silently dropped.
        if stage + 1 != vf.stages.len() {
            return Err(err(
                ln,
                "KERNEL --file= belongs in the final stage — it is the kernel the image boots, \
                 and an earlier stage's disk is not the image",
            ));
        }
        boot_for_file_kernel(&mut vf.boot).map_err(|m| err(ln, &m))?;
    }
    if let Some((ln, stage)) = scratch_at {
        check_scratch(&vf, stage).map_err(|m| err(ln, &m))?;
    }
    Ok(vf)
}

/// What `FROM --container <image> AS <name>` requires, at its own line.
fn check_container_from(
    vf: &VmFile,
    from: &str,
    name: Option<&str>,
) -> std::result::Result<(), String> {
    if from == SCRATCH {
        return Err("FROM --container scratch: a container stage starts from an image, such as docker.io/library/golang:1.23".into());
    }
    if from.starts_with("--") {
        return Err(format!(
            "FROM --container {from}: one flag only, then the image"
        ));
    }
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Err(format!(
            "FROM --container {from} needs AS <name> — a container stage is only reached by COPY --from=<name>"
        ));
    };
    if vf.stages.iter().any(|s| s.name.as_deref() == Some(name)) {
        return Err(format!("two stages are named '{name}'"));
    }
    Ok(())
}

/// What `FROM scratch` requires (ADR-0110). Checked once the whole recipe is
/// read, because `BOOT` and `KERNEL` may come after it.
pub(crate) fn check_scratch(vf: &VmFile, stage: usize) -> std::result::Result<(), String> {
    if stage + 1 != vf.stages.len() {
        return Err(
            "FROM scratch belongs in the final stage — it is the image that boots directly".into(),
        );
    }
    let st = vf.final_stage();
    if st.bootstrap.is_none() {
        return Err(format!(
            "FROM scratch needs BOOTSTRAP <distro>:<release> before its first step — supported: {}",
            bootstrap::RELEASES
                .iter()
                .map(|r| r.reference)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if st.size.is_none() {
        return Err("FROM scratch needs SIZE <n>G — the empty disk has no size of its own".into());
    }
    if !st.steps.iter().any(|s| matches!(s, Step::Kernel(_))) {
        return Err(
            "FROM scratch needs a KERNEL (a package, or --file=) — the floor installs none, so the kernel is a line of the recipe"
                .into(),
        );
    }
    match &vf.boot {
        Some(_) => Ok(()),
        None => Err(
            "FROM scratch needs a BOOT: BOOT direct (no bootloader, the kernel and initrd beside the \
             disk) or BOOT firmware (grub for BIOS and UEFI, on a disk laid out for it)"
                .into(),
        ),
    }
}

/// A `FROM scratch` image that boots through firmware: its disk is laid out
/// for a bootloader and the final stage installs grub (ADR-0110).
pub(super) fn scratch_firmware(vf: &VmFile) -> bool {
    vf.final_stage().bootstrap.is_some() && vf.boot.as_ref().is_some_and(|b| !b.direct)
}

/// The boot of an image whose kernel is a `KERNEL --file=`: direct, always —
/// implied when the recipe says nothing, and `firmware` refused. Shared with
/// `vm.yaml`'s `kernel.file`, so the two front ends cannot disagree.
pub(crate) fn boot_for_file_kernel(boot: &mut Option<BootSpec>) -> std::result::Result<(), String> {
    match boot {
        Some(b) if !b.direct => Err(
            "KERNEL --file= boots directly, so BOOT firmware contradicts it — the \
             bootloader inside the disk does not know this kernel"
                .into(),
        ),
        Some(_) => Ok(()),
        // Implied: a kernel outside the disk can only be booted directly.
        None => {
            *boot = Some(BootSpec {
                direct: true,
                ..Default::default()
            });
            Ok(())
        }
    }
}

/// The final stage's `KERNEL --file=` path, if it has one.
fn final_kernel_file(vf: &VmFile) -> Option<&str> {
    vf.final_stage().steps.iter().find_map(|s| match s {
        Step::Kernel(k) => k.file(),
        _ => None,
    })
}

/// A step that needs the network inside the guest: `INSTALL`, and a `KERNEL`
/// that installs a package (a `--file` kernel is read from the context).
fn needs_network(step: &Step) -> bool {
    match step {
        Step::Install(_) => true,
        Step::Kernel(k) => k.file().is_none(),
        _ => false,
    }
}

fn parse_copy(rest: &str) -> std::result::Result<Step, String> {
    let (from, tail) = match rest.strip_prefix("--from=") {
        Some(t) => {
            let (stage, tail) = t
                .split_once(char::is_whitespace)
                .ok_or_else(|| "COPY --from=<stage> needs <src> <dst>".to_string())?;
            (Some(stage.to_string()), tail.trim())
        }
        None => (None, rest),
    };
    let parts: Vec<&str> = tail.split_whitespace().collect();
    if parts.len() != 2 {
        return Err("COPY needs exactly <src> <dst>".to_string());
    }
    Ok(match from {
        Some(stage) => Step::CopyFrom {
            stage,
            src: parts[0].to_string(),
            dst: parts[1].to_string(),
        },
        None => Step::Copy {
            src: parts[0].to_string(),
            dst: parts[1].to_string(),
        },
    })
}

/// How a `FROM` reference should be obtained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Base {
    /// A distro's published cloud image (`ubuntu:24.04`, `debian:bookworm`,
    /// `rocky:9`) — downloaded and checksum-verified by the existing
    /// per-distro code, which already knows each publisher's quirks (three
    /// different checksum formats between them).
    Distro { distro: String, release: String },
    /// An absolute URL to a qcow2. Verified against `<url>.sha256` when the
    /// publisher offers one; otherwise downloaded over TLS with that stated.
    Url(String),
    /// A VM image already in the local store.
    Local(String),
}

/// Classifies a `FROM`. **Pure**, so every branch is testable without a network.
pub(crate) fn classify_base(from: &str) -> Base {
    if from.starts_with("http://") || from.starts_with("https://") {
        return Base::Url(from.to_string());
    }
    if let Some((d, r)) = from.split_once(':') {
        // Only the distros whose cloud-image layout the builder actually knows.
        // Anything else with a colon is a local tag (`my-image:1.0`), which is
        // the far more common shape — treating it as an unknown distro would
        // turn a working reference into an error.
        // `fedora` joined the list when the official base repository started
        // publishing `fedora-42`: the downloader already knew the layout
        // (`Distro::Fedora`), so leaving it out only meant `FROM fedora:42`
        // resolved as a local tag and failed with "no such local VM image".
        if matches!(d, "ubuntu" | "debian" | "rocky" | "fedora") {
            return Base::Distro {
                distro: d.to_string(),
                release: r.to_string(),
            };
        }
    }
    Base::Local(from.to_string())
}

/// The `Vmfile` a `vm init` writes.
///
/// A scaffold is documentation people actually read, so this one is a working
/// recipe rather than a list of placeholders: it builds a real, bootable image
/// as written, and every line it contains is one the reader can delete.
pub(crate) fn scaffold(name: &str) -> String {
    format!(
        r#"# Vmfile — a bootable qcow2, built from a distro's cloud image.
# (`VMfile` is the same format under its older spelling; keep only one of them.)
#
#   delonix vm image build -t {name}:1.0 .
#   delonix vm create dev --disk {name}:1.0
#
# Builds as written. Delete what you do not need.

# The base. Three forms:
#   ubuntu:24.04 | debian:bookworm            the official delonix base for that
#   rocky:9      | fedora:42                  distro (ghcr), or the distro's own
#                                             cloud image when there is none
#   https://…/whatever.qcow2                  any absolute URL
#   my-other-image:1.0                        one already in `delonix vm image ls`
FROM ubuntu:24.04

# The disk a cloud image ships with is small (a couple of GB). Grow it BEFORE
# anything runs — growing after a RUN that filled it is too late.
SIZE 20G

HOSTNAME {name}

# Runs inside the guest. Offline by default — everything a RUN needs comes from
# the base image or from a COPY — because a build that reaches the internet
# gives a different image depending on when it ran.
#
# These two build as written, with no network:
RUN echo "built by delonix vm image build" > /etc/motd
RUN systemctl enable ssh

# To install packages the guest needs the network, and you ask for it:
#
#   delonix vm image build --network -t {name}:1.0 .
#
# A small image is declared, not cleaned up afterwards. SLIM goes right after
# FROM/SIZE/HOSTNAME — it tells apt/dnf what never to install — then INSTALL
# names what goes in, REMOVE prunes, AUTOSTART --only leaves running only what
# you list, and BUDGET fails the build when the root filesystem grows past it:
#
#   SLIM --docs=off --recommends=off --locales=en
#   INSTALL nginx
#   REMOVE --packages=snapd --services=ModemManager
#   AUTOSTART --only nginx ssh
#   BUDGET 1G

# From the build context into the guest.
# COPY ./site /var/www/html

ENV APP_ENV=production

# An account you can log in as. Give it a key rather than a password when you
# can — a password baked into an image is in every copy of that image.
USER {name}
SSHKEY {name} ~/.ssh/id_ed25519.pub
# PASSWORD {name}:change-me

# Baked-in cloud-init user-data: what the image does on FIRST boot of each
# instance. `vm create` still generates its own per-instance seed (hostname,
# keys) — this is the default underneath it.
# CLOUDINIT ./cloud-init/user-data.yaml

# Defaults recorded in the image, so `vm create` needs no flags.
VCPUS 2
MEMORY 2G
# HYPERVISOR cloud-hypervisor   # or `libvirt` — omit to let `vm create` decide
LABEL org.opencontainers.image.title={name}

# ---------------------------------------------------------------------------
# Multi-stage: build fat, ship thin.
#
# A stage here is a whole bootable disk, not a filesystem layer, so
# `COPY --from=` extracts files out of it. Uncomment to try:
#
# FROM ubuntu:24.04 AS builder
# RUN apt-get update && apt-get install -y build-essential
# COPY ./src /src
# RUN make -C /src
#
# FROM ubuntu:24.04
# COPY --from=builder /src/myapp /usr/local/bin/myapp
"#
    )
}

/// The cloud-init `user-data` a `vm init` writes alongside the `VMfile`.
pub(crate) fn scaffold_cloud_init(name: &str) -> String {
    format!(
        r#"#cloud-config
# Runs on the FIRST boot of each instance created from this image.
#
# Baked into the image by `CLOUDINIT ./cloud-init/user-data.yaml`. `vm create`
# generates its own seed on top (hostname, ssh keys) — this is the default it
# sits on.

hostname: {name}
package_update: false

runcmd:
  - [ systemctl, enable, --now, nginx ]

final_message: "{name} up after $UPTIME seconds"
"#
    )
}

/// Where `vm init` writes the scaffold.
pub(crate) fn init_dir(dir: Option<PathBuf>) -> PathBuf {
    dir.unwrap_or_else(|| PathBuf::from("."))
}

// ===========================================================================
// The builder
// ===========================================================================

use super::vmimage::{CustomizeOp, Distro, VmImage, VmImageStore};

/// Builds the image described by `path`.
///
/// Each stage is a full disk: the base is flattened into a working qcow2,
/// grown if asked, customized offline with `virt-customize`, and kept for
/// later stages to copy out of. Only the last one is stored.
///
/// `virt-customize` runs `--no-network` unless `network` is set. Offline is the
/// default deliberately: a build that reaches the internet from inside the
/// guest is a build whose result depends on when it ran, and it is the reason
/// the offline golden path avoids the DHCP/passt host workarounds entirely.
///
/// It is opt-in rather than absent because the most common thing a `VMfile`
/// wants to do is install a package, and an engine that makes that impossible
/// is not offering a choice — it is just refusing. The reproducibility cost is
/// the caller's to take, once they are told about it.
pub(crate) fn build(
    store: &VmImageStore,
    path: &std::path::Path,
    context: &std::path::Path,
    tag: &str,
    opts: BuildOpts,
) -> Result<()> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    let vf = parse(&text)?;
    build_parsed(store, &vf, context, tag, opts)
}

/// How a recipe is built, as `vm image build` was asked.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BuildOpts {
    /// Sparsify and compress the result.
    pub(crate) compress: bool,
    /// The network inside the builder (`--network`).
    pub(crate) network: bool,
    /// Unfold every step's output.
    pub(crate) verbose: bool,
    /// Stack a `FROM scratch` stage's cached layers (ADR-0113); `--no-cache`
    /// runs every line again.
    pub(crate) use_cache: bool,
    /// Export the last stage's layers and v2 config beside the disk
    /// (`--layered`, ADR-0126 D1). Only a `FROM scratch` last stage has layers.
    pub(crate) layered: bool,
}

impl BuildOpts {
    /// `compress`/`network` as given, quiet, with the cache.
    pub(crate) fn new(compress: bool, network: bool) -> Self {
        Self {
            compress,
            network,
            verbose: false,
            use_cache: true,
            layered: false,
        }
    }
}

/// Copies the files of `from` (no subdirectories: the exported layers are
/// flat) into a new `to`, when a rename cannot cross filesystems.
pub(crate) fn copy_dir_flat(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        std::fs::copy(e.path(), to.join(e.file_name()))?;
    }
    Ok(())
}

/// The build itself, from a recipe that is already parsed — what a `vm.yaml`
/// compiles to (`cmd::vmspec`), so both front ends run the SAME builder.
pub(crate) fn build_parsed(
    store: &VmImageStore,
    vf: &VmFile,
    context: &std::path::Path,
    tag: &str,
    opts: BuildOpts,
) -> Result<()> {
    build_parsed_with(store, vf, context, tag, opts, &[], false)
}

/// [`build_parsed`], with `extra` run after the last stage's own lines, one
/// cached layer per group, as if the recipe had more lines. The official
/// images' recipe (`vm image build --from-scratch`) is a list of operations,
/// not of Vmfile lines; this is how it rides the tree path (ADR-0113 P3)
/// instead of a `virt-customize` over the finished disk. Only a `FROM
/// scratch` last stage takes them. `extra_offline`: they run in a network
/// namespace with nothing in it.
pub(crate) fn build_parsed_with(
    store: &VmImageStore,
    vf: &VmFile,
    context: &std::path::Path,
    tag: &str,
    opts: BuildOpts,
    extra: &[OpGroup],
    extra_offline: bool,
) -> Result<()> {
    let BuildOpts {
        compress,
        network,
        verbose,
        use_cache,
        layered,
    } = opts;
    // Refused before any disk work, like the other recipe errors: a container
    // stage is no disk. A last stage `FROM <image>` builds on that image's
    // layers, and is refused when the image has none (see below).
    if layered && vf.stages.last().is_none_or(|s| s.container) {
        return Err(Error::Invalid(
            super::po::t(
                "--layered exports the layers of a FROM scratch last stage, and this recipe's last stage starts from a disk",
            )
            .to_string(),
        ));
    }
    // Refused before any disk work: finding out after a multi-GiB flatten
    // that the recipe could never run as asked is a slow way to read an error.
    if !extra.is_empty() && vf.stages.last().is_none_or(|s| s.bootstrap.is_none()) {
        return Err(Error::Invalid(
            "operations after the recipe run only on a FROM scratch last stage".into(),
        ));
    }
    if !network && vf.stages.iter().any(|s| s.bootstrap.is_some()) {
        return Err(Error::Invalid(
            super::po::t(
                "BOOTSTRAP needs the network inside the builder — build with --network (it downloads the distro's packages)",
            )
            .to_string(),
        ));
    }
    if !network && vf.stages.iter().any(|s| s.steps.iter().any(needs_network)) {
        return Err(Error::Invalid(
            super::po::t(
                "INSTALL and KERNEL need the network inside the guest — build with --network (a build that reaches the internet is not reproducible; that is why it is opt-in)",
            )
            .to_string(),
        ));
    }
    // A `KERNEL --file=` is read and recognised before any disk work too: a
    // file that is not a bootable kernel is a recipe error, not something to
    // discover after the build, or worse, at the first boot.
    let file_kernel = final_kernel_file(vf)
        .map(|f| read_kernel_file(context, f))
        .transpose()?;
    // Removed when this function returns, by any path: a failed step returns
    // through `?`, and each stage's disk is GiBs (a failed wazuh build left
    // 2.5 GiB in /tmp, measured 2026-12-16).
    let scratch = ScratchDir::new(
        std::env::temp_dir().join(format!("delonix-vmfile-{}", std::process::id())),
    )?;
    let work_dir = scratch.path().to_path_buf();
    // Every stage's disk, by name, so `COPY --from=` can reach it. Unnamed
    // stages are not addressable and so are not kept — matching the Dockerfile
    // rule, and avoiding a directory that grows with every anonymous stage.
    let mut built = Built::default();
    let total = vf.stages.len();
    // `--layered`: the last stage's layers, moved into the store with the disk.
    let layers_out = work_dir.join("layers");
    let mut last: Option<PathBuf> = None;
    // What the final stage measured inside the image — the source of
    // `kernel_version` when the build could read it.
    let mut measured: Option<slim::Footprint> = None;
    // The FINAL stage's base, when it is a local image — what the result
    // inherits its distro and kernel from. `None` for a URL or a `--from=`
    // stage, and that absence is the honest answer rather than a guess.
    let base_meta = store.get(&vf.final_stage().from).ok();

    // BEFORE `resolve_base` below, which downloads the cloud image: a `COPY`
    // source that is not on this machine is knowable now, and finding it after
    // the download costs the image and a guest boot for nothing (#1042).
    refuse_missing_copy_sources(vf, context)?;
    // And the host tools, for the same reason (finding 8 of the e2e battery).
    super::vmimage::refuse_missing_tools(&required_tools(vf))?;
    warn_cloudinit_lists(vf, context);

    // One live line per step, folded output, and a ✗ that unfolds it — the
    // shape a CI log has, because a build IS a pipeline and reading it as a
    // wall of virt-customize output is how a failure hides in plain sight.
    let mut prog = super::output::Progress::new().with_verbose(verbose);

    for (i, stage) in vf.stages.iter().enumerate() {
        let label = stage
            .name
            .clone()
            .unwrap_or_else(|| format!("stage-{}", i + 1));
        eprintln!(
            "{}",
            super::po::tf(
                "[{n}/{total}] {label}: FROM {from}",
                &[
                    ("n", &(i + 1).to_string()),
                    ("total", &total.to_string()),
                    ("label", &label),
                    ("from", &stage.from),
                ],
            )
        );
        if stage.container {
            // ADR-0113 P2: built as `delonix build` builds a stage, and what the
            // stages after it copy out of it is copied onto this host now. The
            // container goes with this call.
            let name = stage
                .name
                .as_deref()
                .expect("parse refuses a container stage without AS");
            let wanted = copies_out_of(vf, name);
            super::build::with_container_stage(
                context,
                &stage.from,
                &container_steps(stage),
                use_cache,
                if network {
                    super::build::BuildNet::Default
                } else {
                    super::build::BuildNet::None
                },
                label.clone(),
                &mut prog,
                |cs| {
                    for (k, src) in wanted.iter().enumerate() {
                        let out = work_dir.join(format!("{name}-out-{k}"));
                        std::fs::create_dir_all(&out)?;
                        let got = cs.copy_out(src, &out).map_err(|e| {
                            Error::Invalid(format!("COPY --from={name} {src}: {e}"))
                        })?;
                        built
                            .copied_out
                            .insert((name.to_string(), src.clone()), got);
                    }
                    Ok(())
                },
            )?;
            continue;
        }
        // OUTSIDE the step below on purpose: resolving the base prints a line
        // of its own (which base was used, and whether it was already here),
        // and a spinner rewriting its line underneath another writer produces
        // neither of the two.
        let disk = work_dir.join(format!("{label}.qcow2"));
        // `--layered` on a last stage `FROM <image>` (ADR-0126, the owner's
        // decision of 2026-12-18): the stage runs on the base's own layers, so
        // the image it makes publishes them under the base's digests.
        let on_base = if stage.bootstrap.is_none() && layered && i + 1 == total {
            let base_disk = resolve_base(store, &stage.from, &built)?;
            Some(
                super::vmfile_tree::layered_base(&base_disk)?.ok_or_else(|| {
                    Error::Invalid(super::po::tf(
                        "--layered builds on the layers of its base, and FROM {from} has none in this store: pull its layered tag (`vm image pull`), or build it with `--layered`",
                        &[("from", &stage.from)],
                    ))
                })?,
            )
        } else {
            None
        };
        let start = match (&stage.bootstrap, &on_base) {
            (Some(b), _) => Some(super::vmfile_tree::TreeStart::Bootstrap(b)),
            (None, Some(base)) => Some(super::vmfile_tree::TreeStart::Base(base)),
            (None, None) => None,
        };
        if let Some(start) = start {
            // `FROM scratch` (ADR-0113): the tree path builds, measures and
            // finishes the whole stage, the last stage's tail included.
            let tree = super::vmfile_tree::TreeStage {
                vf,
                stage,
                start,
                last: i + 1 == total,
                extra: if i + 1 == total { extra } else { &[] },
                extra_offline,
                context,
                built: &built,
                work_dir: &work_dir,
                label: &label,
                disk: &disk,
                use_cache,
                file_kernel: file_kernel.as_ref().map(|k| k.version.as_str()),
                layered: (layered && i + 1 == total).then_some(layers_out.as_path()),
            };
            if let Some(f) = super::vmfile_tree::build_stage(&tree, &mut prog)? {
                measured = Some(f);
            }
            if let Some(n) = &stage.name {
                built.disks.insert(n.clone(), disk.clone());
            }
            last = Some(disk);
            continue;
        } else {
            let base = resolve_base(store, &stage.from, &built)?;
            // Flatten: no backing file in the artifact, so the result does not
            // depend on a base still being on this machine later.
            prog.step(super::po::t("preparing the disk"), "📦");
            super::vmimage::run_tool(
                "qemu-img",
                &[
                    "convert",
                    "-O",
                    "qcow2",
                    &base.to_string_lossy(),
                    &disk.to_string_lossy(),
                ],
            )?;
            if let Some(size) = &stage.size {
                // BEFORE the customization, always: growing after a `RUN` that
                // filled the disk is too late, and that is why `SIZE` is a stage
                // property rather than a step you can misplace.
                super::vmimage::run_tool("qemu-img", &["resize", &disk.to_string_lossy(), size])?;
            }
            prog.ok();
        }

        let mut ops = stage_ops(stage, context, &built, &work_dir, &label)?;
        let measure = i + 1 == total && final_stage_tail(vf, &mut ops);
        if !ops.is_empty() {
            let mut args = super::vmimage::customize_args(&disk, &ops);
            if !network {
                args.push("--no-network".into());
            }
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            prog.step(
                &super::po::tf(
                    "{n} steps inside the guest",
                    &[("n", &ops.len().to_string())],
                ),
                "🔧",
            );
            super::vmimage::run_tool("virt-customize", &argv)?;
            prog.ok();
        }
        if measure {
            measured = Some(measure_and_check(
                &disk,
                vf.budget,
                file_kernel.as_ref().map(|k| k.version.as_str()),
            )?);
        }
        if let Some(n) = &stage.name {
            built.disks.insert(n.clone(), disk.clone());
        }
        last = Some(disk);
    }

    let final_disk = last.expect("parse guarantees >= 1 stage");
    // BOOT direct: out of the disk BEFORE compression (the flattened disk is
    // what virt-copy-out reads fastest), into the store AFTER the qcow2.
    let direct = match &vf.boot {
        Some(b) if b.direct => {
            prog.step(
                super::po::t(if file_kernel.is_some() {
                    "placing the kernel (KERNEL --file)"
                } else {
                    "extracting the kernel and initrd"
                }),
                "🐧",
            );
            let d = match &file_kernel {
                Some(k) => file_boot(&final_disk, &work_dir, k, b)?,
                None => extract_boot(&final_disk, &work_dir, measured.as_ref(), b)?,
            };
            prog.ok();
            if b.purge_bootloader {
                prog.step(
                    super::po::t("removing the boot partitions (BOOT --purge-bootloader)"),
                    "🧹",
                );
                let gone = drop_boot_partitions(&final_disk)?;
                prog.ok();
                eprintln!(
                    "  {}",
                    super::po::tf(
                        "boot partitions removed: {parts}",
                        &[(
                            "parts",
                            &if gone.is_empty() {
                                super::po::t("none on this disk").to_string()
                            } else {
                                gone.join(", ")
                            }
                        )],
                    )
                );
            }
            Some(d)
        }
        _ => None,
    };
    if compress {
        prog.step(super::po::t("compacting the image"), "🗜");
    }
    let out = finalize(&work_dir, &final_disk, compress)?;
    prog.ok();
    // Closed before the tag goes to stdout: the last step's line must not land
    // after the one piece of output a script reads.
    drop(prog);
    let data = std::fs::read(&out)?;
    let digest = format!("sha256:{}", super::vmimage::hex_sha256(&data));
    let size = data.len() as u64;
    super::vmimage::refuse_replacing_in_use(
        &super::util::state_root(),
        &store.qcow2_path(tag),
        tag,
    )?;
    super::vmimage::install_image_file(&out, &store.qcow2_path(tag))?;
    // A rebuild under the same tag must not leave the previous build's kernel
    // or initrd beside the new qcow2: an image with no initrd (a `--file`
    // kernel) or no direct boot at all would otherwise carry a stale one.
    for side in [store.kernel_path(tag), store.initrd_path(tag)] {
        let _ = std::fs::remove_file(side);
    }
    // Nor the previous build's layers: they describe another disk.
    let _ = std::fs::remove_dir_all(store.layers_dir(tag));
    if layered {
        let to = store.layers_dir(tag);
        if std::fs::rename(&layers_out, &to).is_err() {
            copy_dir_flat(&layers_out, &to)?;
        }
    }
    if let Some(d) = &direct {
        let mut sides = vec![(&d.kernel, store.kernel_path(tag))];
        if let Some(i) = &d.initrd {
            sides.push((i, store.initrd_path(tag)));
        }
        for (from, to) in sides {
            std::fs::rename(from, &to).or_else(|_| std::fs::copy(from, &to).map(|_| ()))?;
        }
    }
    drop(scratch);

    // `FROM ubuntu:24.04` named no local image, but it was built on one: the
    // official base `resolve_base` took. That base knows its distro and
    // release, and an appliance published without them was annotated with the
    // `FROM` ref as its release and no distro (ADR-0126 D-P3 d).
    let base_meta = base_meta.or_else(|| official_base_meta(store, &vf.final_stage().from));
    let img = VmImage {
        name: tag.to_string(),
        tag: tag.to_string(),
        digest,
        size,
        // The recipe's own base, not a distro release this builder chose —
        // recording `ubuntu 24.04` for an image built `FROM https://…` would
        // be a guess presented as a fact.
        // Inherited from a local base, and the recipe's own `FROM` otherwise.
        //
        // Half-inheriting was measurably worse than not inheriting: taking the
        // distro from the base while leaving this as the FROM ref made
        // `vm image ls` print `debian/delonix-vm-base:debian-bookworm` in the
        // DISTRO column — a distro glued to an image name. Either both come
        // from the base (which knows them, so it is not a guess) or neither
        // does.
        ubuntu_release: base_meta
            .as_ref()
            .and_then(|b| b.ubuntu_release.clone())
            .or_else(|| Some(vf.final_stage().from.clone())),
        k8s_version: None,
        created_unix: super::vmimage::now_unix(),
        // INHERITED from the base when the `FROM` is a local image, and left
        // unknown otherwise.
        //
        // A build customizes a rootfs; it does not swap the distro or the
        // kernel. Recording `None` for both meant `vm image ls` — the command
        // whose whole job is to say what an image IS — showed `-` under KERNEL
        // and DISTRO for every image this engine built, while showing them for
        // the very base it was built from. Measured: building `FROM
        // delonix-vm-base:debian-bookworm` (kernel `6.1.0-52-cloud-amd64`,
        // distro `debian/bookworm`) produced a row with both columns empty.
        //
        // Inheriting only from a LOCAL base is the honest half: a `FROM
        // https://…` gives nothing to inherit, and guessing a distro from a URL
        // would be a guess presented as a fact — the same reason
        // `ubuntu_release` records the recipe's own `FROM` rather than a
        // release this builder picked.
        // Read from the image itself when the final stage was measured (the
        // kernel KERNEL recorded, or the one installed), so every Vmfile build
        // records its kernel (ADR-0103) — not only those whose base was local.
        // A direct-boot image records the kernel it actually boots first: for
        // `KERNEL --file=` that is not a kernel the guest holds at all.
        kernel_version: direct
            .as_ref()
            .map(|d| d.boot.kernel_version.clone())
            .or_else(|| measured.as_ref().and_then(|f| f.kernel.clone()))
            .or_else(|| base_meta.as_ref().and_then(|b| b.kernel_version.clone())),
        // A scratch image knows its distro: it is the one it bootstrapped.
        distro: base_meta
            .as_ref()
            .and_then(|b| b.distro.clone())
            .or_else(|| {
                vf.final_stage()
                    .bootstrap
                    .as_ref()
                    .map(|b| b.release.distro.to_string())
            }),
        // `VCPUS`/`MEMORY`/`HYPERVISOR` from the VMfile, if given — `vm
        // create` applies them when the disk resolves to this image AND the
        // caller did not already say otherwise (CLI flag, env var, or
        // persisted default). Previously parsed but never wired anywhere —
        // fixed here, the same "dead code with no caller yet" class of gap
        // this repo's own audits keep finding (see AGENTS.md).
        default_vcpus: vf.vcpus,
        default_memory: vf.memory.clone(),
        default_backend: vf.backend.clone(),
        // A VMfile build starts `FROM` a cloud image and is customized by
        // cloud-init on first boot — that is the whole premise of the format.
        cloud_init: Some(true),
        // A VMfile build runs the recipe its author wrote, not the golden
        // one, so it emits no inventory — but the builder's provenance still
        // holds.
        packages: None,
        packages_sha256: None,
        built_by: Some(format!("delonix {}", env!("CARGO_PKG_VERSION"))),
        base_sha256: None,
        boot: direct.map(|d| d.boot),
        firmware: None,
        appliance: None,
    };
    store.save(&img)?;
    println!("{tag}");
    Ok(())
}

/// A random filesystem UUID, from the kernel.
pub(super) fn new_fs_uuid() -> Result<String> {
    let u = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?
        .trim()
        .to_string();
    if !kernel::valid_uuid(&u) {
        return Err(Error::Invalid(format!("FROM scratch: bad UUID '{u}'")));
    }
    Ok(u)
}

/// What only the FINAL stage gets, appended to its operations; returns whether
/// the image is measured.
///
/// - **Identity reset** (when the stage is customized and `reset_identity`):
///   measured on the first real samba build (2026-11-27) — the base Debian
///   image had an empty `/etc/machine-id`, the built one had
///   `eb1e5a33…` (a postinst of `INSTALL` generated it) and no SSH host keys.
///   Every VM cloned from it would share one machine-id (one DHCP client-id,
///   one lease — the bug `vmimage` already records for the golden recipe).
///   Emptied, each clone gets its own id at boot (see
///   [`slim::identity_reset_ops`] for why empty and not `uninitialized`). It
///   runs after AUTOSTART, so nothing re-creates it.
/// - **Measurement**: whenever the stage is customized anyway (it rides the
///   same `virt-customize` run, at no extra boot of the appliance), and always
///   when there is a BUDGET to hold it to. A recipe that touches nothing is
///   not made to pay for a run it did not need.
pub(super) fn final_stage_tail(vf: &VmFile, ops: &mut Vec<CustomizeOp>) -> bool {
    let grub = scratch_firmware(vf).then(|| vf.boot.as_ref().and_then(|b| b.cmdline.as_deref()));
    final_stage_tail_with(vf, grub, ops)
}

/// [`final_stage_tail`], told whether the disk needs grub written (`Some`,
/// with the cmdline it boots with) by the caller. A `--layered` build on a
/// `BOOT firmware` base (ADR-0126 D1) needs it although its recipe says no
/// `BOOT`: the base's `grub.cfg` names the base's filesystem UUID, and the new
/// disk has its own. Without it the GLPI on its base came up to grub and
/// never found its root (measured 2026-12-18).
pub(super) fn final_stage_tail_with(
    vf: &VmFile,
    grub: Option<Option<&str>>,
    ops: &mut Vec<CustomizeOp>,
) -> bool {
    // Before the identity reset: a held kernel is part of what the image is.
    if vf.boot.as_ref().is_some_and(|b| b.direct) {
        ops.push(kernel::hold_op());
    }
    // Before the measurement, so the footprint and the BUDGET see the image
    // without its bootloader.
    if vf.boot.as_ref().is_some_and(|b| b.purge_bootloader) {
        ops.push(kernel::purge_bootloader_op());
    }
    // FROM scratch + BOOT firmware: grub, after every step (the kernel and the
    // initrd are in /boot by then), and before the footprint, which counts it.
    if let Some(cmdline) = grub {
        ops.push(kernel::bootloader_op(cmdline));
    }
    let customized = !ops.is_empty();
    if customized && vf.reset_identity {
        ops.extend(slim::identity_reset_ops());
    }
    let measure = customized || vf.budget.is_some();
    if measure {
        ops.push(slim::footprint_op());
    }
    measure
}

/// A direct-boot image's kernel and initrd, out of the disk (or the context)
/// and ready to move into the store. No initrd for a `KERNEL --file=` kernel.
struct ExtractedBoot {
    kernel: PathBuf,
    initrd: Option<PathBuf>,
    boot: super::vmimage::ImageBoot,
}

/// A `KERNEL --file=` kernel, confined to the context and recognised.
struct ContextKernel {
    path: PathBuf,
    version: String,
}

/// Reads `KERNEL --file=<f>` out of the build context — confined to it like
/// `COPY` — and checks it is a kernel a VM can boot directly.
fn read_kernel_file(context: &Path, f: &str) -> Result<ContextKernel> {
    let path = super::build::safe_join(context, f)?;
    let bytes = std::fs::read(&path).map_err(|e| {
        Error::Invalid(super::po::tf(
            "KERNEL --file={f}: cannot read {path} ({err})",
            &[
                ("f", f),
                ("path", &path.display().to_string()),
                ("err", &e.to_string()),
            ],
        ))
    })?;
    let k = kernel::inspect_kernel_file(&bytes)
        .map_err(|m| Error::Invalid(format!("KERNEL --file={f}: {m}")))?;
    Ok(ContextKernel {
        path,
        version: k.version,
    })
}

/// The boot of a `KERNEL --file=` image: that file as the kernel, no initrd,
/// and the root named by its GPT partition ([`root_partuuid`]) — the one name
/// a kernel can resolve with no initrd.
fn file_boot(
    disk: &Path,
    work_dir: &Path,
    k: &ContextKernel,
    spec: &BootSpec,
) -> Result<ExtractedBoot> {
    let out = work_dir.join("boot");
    std::fs::create_dir_all(&out)?;
    let kernel = out.join("vmlinuz");
    std::fs::copy(&k.path, &kernel)?;
    let root = root_partuuid(disk)?;
    Ok(ExtractedBoot {
        boot: super::vmimage::ImageBoot {
            kernel_version: k.version.clone(),
            kernel_sha256: super::vmimage::hex_sha256_file(&kernel)?,
            initrd_sha256: None,
            cmdline: kernel::boot_cmdline(
                &kernel::RootRef::PartUuid(root),
                spec.cmdline.as_deref(),
            ),
            bootloader_purged: spec.purge_bootloader,
        },
        kernel,
        initrd: None,
    })
}

/// Copies the image's kernel and initrd out of the final disk and builds its
/// command line (ADR-0103 P2).
///
/// - The kernel version is the one the final stage measured inside the image
///   (`KERNEL` recorded it, or the one installed) — never `uname -r`.
/// - The kernel is `/boot/vmlinuz-<v>` (Debian/Ubuntu, and Fedora's copy) or
///   `/lib/modules/<v>/vmlinuz`; the initrd is `/boot/initrd.img-<v>`
///   (initramfs-tools) or `/boot/initramfs-<v>.img` (dracut). No initrd is an
///   error: a distro kernel cannot boot without one (measured on Debian's
///   cloud kernel — `virtio_blk` is a module).
/// - `root=UUID=` is read from the disk ([`root_uuid`]), never guessed.
fn extract_boot(
    disk: &Path,
    work_dir: &Path,
    measured: Option<&slim::Footprint>,
    spec: &BootSpec,
) -> Result<ExtractedBoot> {
    let v = measured
        .and_then(|f| f.kernel.clone())
        .ok_or_else(|| {
            Error::Invalid(
                super::po::t("BOOT direct: could not tell which kernel the image boots — it has no /boot/vmlinuz-<version>")
                    .to_string(),
            )
        })?;
    let out = work_dir.join("boot");
    std::fs::create_dir_all(&out)?;
    let disk_s = disk.to_string_lossy();
    let copy_first = |candidates: &[String]| -> Option<PathBuf> {
        candidates.iter().find_map(|c| {
            let ok = std::process::Command::new("virt-copy-out")
                .args(["-a", &disk_s, c, &out.to_string_lossy()])
                .output()
                .ok()
                .is_some_and(|o| o.status.success());
            let name = Path::new(c).file_name()?;
            ok.then(|| out.join(name)).filter(|p| p.is_file())
        })
    };
    let kernel = copy_first(&[
        format!("/boot/vmlinuz-{v}"),
        format!("/lib/modules/{v}/vmlinuz"),
    ])
    .ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "BOOT direct: kernel {v} has no vmlinuz in /boot or /lib/modules/{v}",
            &[("v", &v)],
        ))
    })?;
    let initrd = copy_first(&[format!("/boot/initrd.img-{v}"), format!("/boot/initramfs-{v}.img")])
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "BOOT direct: kernel {v} has no initrd in /boot — a distro kernel cannot reach its root disk without one (add INITRD --modules=…)",
                &[("v", &v)],
            ))
        })?;
    // Fixed names, so the same-named file of two kernels never collides.
    let (k, i) = (out.join("vmlinuz"), out.join("initrd"));
    std::fs::rename(&kernel, &k)?;
    std::fs::rename(&initrd, &i)?;
    let uuid = root_uuid(disk)?;
    Ok(ExtractedBoot {
        boot: super::vmimage::ImageBoot {
            kernel_version: v,
            kernel_sha256: super::vmimage::hex_sha256_file(&k)?,
            initrd_sha256: Some(super::vmimage::hex_sha256_file(&i)?),
            cmdline: kernel::boot_cmdline(&kernel::RootRef::Uuid(uuid), spec.cmdline.as_deref()),
            bootloader_purged: spec.purge_bootloader,
        },
        kernel: k,
        initrd: Some(i),
    })
}

/// One read-only `guestfish` call on `disk`, its stdout trimmed.
fn guestfish(disk: &Path, args: &[&str]) -> Result<String> {
    let o = std::process::Command::new("guestfish")
        .args(["--ro", "-a", &disk.to_string_lossy(), "run", ":"])
        .args(args)
        .output()
        .map_err(|e| Error::Invalid(format!("guestfish: {e}")))?;
    if !o.status.success() {
        return Err(Error::Invalid(format!(
            "guestfish {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// GPT partition types a firmware boot needs and a direct boot does not.
const BOOT_PARTITION_TYPES: &[(&str, &str)] = &[
    ("C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "ESP"),
    ("21686148-6449-6E6F-744E-656564454649", "BIOS boot"),
];

/// `BOOT direct --purge-bootloader`, on the host: the ESP and the BIOS boot
/// partition are zeroed (so the sparsified qcow2 does not carry their blocks)
/// and deleted from the GPT. Run after the guest's purge took their `fstab`
/// line, and after the boot was read from the disk; the root partition keeps
/// its number and its GUID (GPT does not renumber), so `root=PARTUUID=` holds.
///
/// libguestfs' inspection does not mount an ESP named `PARTUUID=` in `fstab`
/// (measured on trixie's cloud image: `/boot/efi` was empty inside
/// `virt-customize`, and the partition held shim and grub, 8.7 MiB), so the
/// guest cannot empty it itself. A disk that is not GPT keeps its partitions,
/// and the report says none were removed.
fn drop_boot_partitions(disk: &Path) -> Result<Vec<String>> {
    let root = root_device(disk)?;
    let dev = guestfish(disk, &["part-to-dev", &root])?;
    if guestfish(disk, &["part-get-parttype", &dev])? != "gpt" {
        return Ok(Vec::new());
    }
    let mut script = Vec::new();
    let mut gone = Vec::new();
    for n in partition_numbers(&guestfish(disk, &["part-list", &dev])?) {
        let part = format!("{dev}{n}");
        if part == root {
            continue;
        }
        let ty = guestfish(disk, &["part-get-gpt-type", &dev, &n.to_string()])?;
        if let Some((_, name)) = BOOT_PARTITION_TYPES
            .iter()
            .find(|(t, _)| t.eq_ignore_ascii_case(ty.trim()))
        {
            script.push(format!("zero-device {part}"));
            script.push(format!("part-del {dev} {n}"));
            gone.push(format!("{part} ({name})"));
        }
    }
    if script.is_empty() {
        return Ok(gone);
    }
    let o = std::process::Command::new("guestfish")
        .args(["-a", &disk.to_string_lossy(), "run"])
        .args(
            script
                .iter()
                .flat_map(|c| std::iter::once(":").chain(c.split(' '))),
        )
        .output()
        .map_err(|e| Error::Invalid(format!("guestfish: {e}")))?;
    if !o.status.success() {
        return Err(Error::Invalid(format!(
            "BOOT --purge-bootloader: removing {}: {}",
            gone.join(", "),
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    Ok(gone)
}

/// Every partition number that guestfish's `part-list` reports.
fn partition_numbers(list: &str) -> Vec<u32> {
    list.lines()
        .filter_map(|l| l.trim().strip_prefix("part_num: "))
        .filter_map(|n| n.trim().parse().ok())
        .collect()
}

/// The GUID of the GPT partition holding the image's root filesystem — what
/// `root=PARTUUID=` names. The kernel resolves it with no initrd; `UUID=` it
/// cannot (measured with Cloud Hypervisor's kernel: «Cannot open root device
/// "UUID=…"», and the same disk booted with `PARTUUID=`).
///
/// Fail-closed: a root that is not a partition (LVM, as on RHEL's images) or
/// sits on an MBR disk is refused, by name, rather than booted with a guess.
fn root_partuuid(disk: &Path) -> Result<String> {
    let root = root_device(disk)?;
    let refuse = |why: &str| {
        Error::Invalid(super::po::tf(
            "KERNEL --file=: the root filesystem {root} {why} — a kernel with no initrd can only find a root on a GPT partition (root=PARTUUID=)",
            &[("root", &root), ("why", why)],
        ))
    };
    let dev = guestfish(disk, &["part-to-dev", &root])
        .map_err(|_| refuse(super::po::t("is not a partition")))?;
    let n = guestfish(disk, &["part-to-partnum", &root])?;
    let kind = guestfish(disk, &["part-get-parttype", &dev])?;
    if kind != "gpt" {
        return Err(refuse(&super::po::tf(
            "is on a «{kind}» partition table",
            &[("kind", &kind)],
        )));
    }
    let guid = guestfish(disk, &["part-get-gpt-guid", &dev, &n])?.to_ascii_lowercase();
    if !kernel::valid_uuid(&guid) {
        return Err(refuse(&super::po::tf(
            "has no usable partition GUID ('{guid}')",
            &[("guid", &guid)],
        )));
    }
    Ok(guid)
}

/// The image's root device, from libguestfs' own inspection (the same one
/// virt-customize uses to find the guest). Exactly one operating system.
fn root_device(disk: &Path) -> Result<String> {
    let roots = guestfish(disk, &["inspect-os"])?;
    match roots.lines().collect::<Vec<_>>().as_slice() {
        [one] => Ok(one.trim().to_string()),
        other => Err(Error::Invalid(super::po::tf(
            "BOOT direct: expected one operating system on the disk, found {n}",
            &[("n", &other.len().to_string())],
        ))),
    }
}

/// The UUID of the image's root filesystem (`vfs-uuid` of [`root_device`]).
fn root_uuid(disk: &Path) -> Result<String> {
    let root = root_device(disk)?;
    let uuid = guestfish(disk, &["vfs-uuid", &root])?;
    if !kernel::valid_uuid(&uuid) {
        return Err(Error::Invalid(super::po::tf(
            "BOOT direct: the root filesystem {root} has no usable UUID ('{uuid}')",
            &[("root", &root), ("uuid", &uuid)],
        )));
    }
    Ok(uuid)
}

/// Reads back what [`slim::footprint_op`] measured inside the final disk,
/// prints it, and holds it to the `BUDGET`.
///
/// Without a budget the measurement is a report, so a disk it cannot read only
/// warns. With one it is a gate, and an unreadable measurement fails the build
/// (`slim::check_budget`).
///
/// With a `KERNEL --file=` kernel, that kernel is the image's — not whatever
/// packaged kernel the guest still holds — and it has no initrd.
pub(super) fn measure_and_check(
    disk: &Path,
    budget: Option<u64>,
    file_kernel: Option<&str>,
) -> Result<slim::Footprint> {
    let text = std::process::Command::new("virt-cat")
        .args(["-a", &disk.to_string_lossy(), slim::FOOTPRINT_PATH])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let mut f = text
        .as_deref()
        .map(slim::parse_footprint)
        .unwrap_or_default();
    if let Some(v) = file_kernel {
        f.kernel = Some(v.to_string());
        f.initrd = None;
        f.kernel_from_file = true;
    }
    if f.root.is_some() {
        eprintln!("{}", slim::report(&f));
    } else if budget.is_none() {
        eprintln!(
            "{} {}",
            super::po::t("warning:"),
            super::po::t("the image's footprint could not be read back")
        );
    }
    if let Some(b) = budget {
        slim::check_budget(&f, b)?;
    }
    Ok(f)
}

/// The record of the official base a `FROM <distro>:<release>` was built on,
/// when there is one in the store: [`resolve_base`] takes it before the
/// distro's cloud image, and only when it is there (or was just pulled). A
/// build that fell back to the cloud image finds none, and inherits nothing.
fn official_base_meta(store: &VmImageStore, from: &str) -> Option<super::vmimage::VmImage> {
    match classify_base(from) {
        Base::Distro { distro, release } => store
            .get(&format!("delonix-vm-base:{distro}-{release}"))
            .ok(),
        _ => None,
    }
}

/// Gets the qcow2 for a `FROM`, downloading it when needed.
fn resolve_base(store: &VmImageStore, from: &str, built: &Built) -> Result<PathBuf> {
    // A previous stage by name wins over everything: it is the one reference
    // that cannot mean anything else.
    if let Some(p) = built.disks.get(from) {
        return Ok(p.clone());
    }
    match classify_base(from) {
        Base::Distro { distro, release } => {
            // The project's own base for this distro/release wins over the
            // distro's cloud image: it is the one this engine builds, tests and
            // publishes, and when it is already local the build reaches nothing
            // at all. Falls through to the publisher when there is no official
            // base or the registry cannot be reached — see
            // `vmimage::official_distro_base`.
            if let Some(p) = super::vmimage::official_distro_base(store, &distro, &release)? {
                return Ok(p);
            }
            let d = match distro.as_str() {
                "ubuntu" => Distro::Ubuntu,
                "debian" => Distro::Debian,
                "fedora" => Distro::Fedora,
                _ => Distro::Rocky,
            };
            eprintln!(
                "{}",
                super::po::tf(
                    "FROM {d}:{r}: no official delonix base for it — falling back to the distro's own cloud image",
                    &[("d", &distro), ("r", &release)],
                )
            );
            super::vmimage::download_base(store, d, &release)
        }
        Base::Url(url) => super::vmimage::download_url_base(store, &url),
        Base::Local(name) => {
            let p = store.qcow2_path(&name);
            if p.exists() {
                return Ok(p);
            }
            Err(Error::Invalid(super::po::tf(
                "FROM {name}: no such local VM image, and it is not a URL nor a known cloud image (ubuntu:/debian:/rocky:) — see `delonix vm image ls`",
                &[("name", &name)],
            )))
        }
    }
}

/// What a `COPY <src> <dst>` becomes inside the guest, with the meaning a
/// Dockerfile gives it: a directory's CONTENTS land in `<dst>`, which is
/// created; a file lands in `<dst>` when that is a directory (or ends in `/`),
/// and otherwise becomes `<dst>`.
///
/// `virt-customize --copy-in SRC:DIR` means something else — it puts SRC
/// INSIDE a directory that must already exist — and passing `<dst>` to it
/// verbatim made the obvious recipes fail: `COPY repo /tmp/repo` and the
/// documented `COPY --from=builder /src/app /usr/local/bin/app` both ended in
/// «target … is not a directory» (measured 2026-10-10 building the test guest
/// image, completion plan N4).
///
/// For a file whose `<dst>` has no trailing `/`, whether `<dst>` is a directory
/// is only known inside the guest, so the choice is made there: the file is
/// copied into a scratch directory and moved by the guest's own shell. Deciding
/// it here would have to guess — and guessing «a file path» for `COPY app.conf
/// /etc` would have put a file named `etc` over a directory.
///
/// What lands is owned by root (`0:0`), as a Dockerfile's `COPY` without
/// `--chown` leaves it. `--copy-in` keeps the HOST owner, so before this every
/// copied file belonged to uid 1000 in the guest, and sudo then IGNORED a
/// copied `/etc/sudoers.d/90-delonix` ("is owned by uid 1000, should be 0"):
/// the `delonix` user had no sudo on the glpi image published on 2026-12-16
/// (measured on the monitoring image built the same night).
fn copy_ops(src: &std::path::Path, dst: &str, step: usize) -> Result<Vec<CustomizeOp>> {
    let q = super::remote::shell_quote;
    let dir_of = |d: &str| {
        let d = d.trim_end_matches('/');
        if d.is_empty() {
            "/".to_string()
        } else {
            d.to_string()
        }
    };
    if src.is_dir() {
        let to = dir_of(dst);
        let mut kids = std::fs::read_dir(src)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        kids.sort();
        let mut ops = vec![CustomizeOp::RunCommand(format!("mkdir -p {}", q(&to)))];
        let mut landed = Vec::new();
        for k in kids {
            if let Some(n) = k.file_name() {
                landed.push(q(&format!(
                    "{}/{}",
                    to.trim_end_matches('/'),
                    n.to_string_lossy()
                )));
            }
            ops.push(CustomizeOp::CopyIn(k, to.clone()));
        }
        if !landed.is_empty() {
            ops.push(CustomizeOp::RunCommand(format!(
                "chown -R 0:0 {}",
                landed.join(" ")
            )));
        }
        return Ok(ops);
    }
    let name = src
        .file_name()
        .ok_or_else(|| Error::Invalid(format!("COPY: bad source '{}'", src.display())))?
        .to_string_lossy()
        .into_owned();
    if dst.ends_with('/') {
        let to = dir_of(dst);
        let landed = format!("{}/{name}", to.trim_end_matches('/'));
        return Ok(vec![
            CustomizeOp::RunCommand(format!("mkdir -p {}", q(&to))),
            CustomizeOp::CopyIn(src.to_path_buf(), to),
            CustomizeOp::RunCommand(format!("chown -R 0:0 {}", q(&landed))),
        ]);
    }
    let scratch = format!("/tmp/.delonix-copy-{step}");
    let landed = format!("{scratch}/{name}");
    Ok(vec![
        CustomizeOp::RunCommand(format!("mkdir -p {}", q(&scratch))),
        CustomizeOp::CopyIn(src.to_path_buf(), scratch.clone()),
        CustomizeOp::RunCommand(format!(
            "chown -R 0:0 {f} && if [ -d {d} ]; then mv -f {f} {d}/; else mkdir -p \"$(dirname {d})\" && mv -f {f} {d}; fi && rmdir {s}",
            d = q(dst),
            f = q(&landed),
            s = q(&scratch),
        )),
    ])
}

/// The host tools this build will run and cannot do without, read off the
/// recipe alone — the same conditions `build_parsed` and its helpers branch
/// on. `virt-sparsify` (compression goes on without it) and `virt-cat`
/// without a `BUDGET` (the footprint is then only reported) are left out.
pub(crate) fn required_tools(vf: &VmFile) -> Vec<&'static str> {
    let mut t = std::collections::BTreeSet::from(["qemu-img"]);
    for s in &vf.stages {
        if s.container {
            // Built as `delonix build` builds a stage: no VM tool at all.
            continue;
        }
        if let Some(b) = &s.bootstrap {
            // The tree path (ADR-0113): chroots in a mount namespace, and the
            // tree made a disk with e2fsprogs. The rpm family's SELinux
            // relabel is the one step left for an appliance.
            t.extend(["unshare", "chroot", "sfdisk", "mkfs.ext4", "debugfs"]);
            if matches!(b.release.family, bootstrap::Family::Dnf(_)) {
                t.insert("virt-customize");
            }
        } else if s.hostname.is_some() || s.slim.is_some() || !s.steps.is_empty() {
            t.insert("virt-customize");
        }
        // Out of a VM stage's disk; a container stage's files are copied out
        // of its tree, with no tool.
        if s.steps.iter().any(|st| {
            matches!(st, Step::CopyFrom { stage, .. } if !vf.stages.iter().any(|c| c.container && c.name.as_deref() == Some(stage.as_str())))
        }) {
            t.insert("virt-copy-out");
        }
    }
    let direct = vf.boot.as_ref().is_some_and(|b| b.direct);
    let purge = vf.boot.as_ref().is_some_and(|b| b.purge_bootloader);
    // `final_stage_tail`: these add steps inside the guest, and so does the
    // footprint a BUDGET is checked against. A scratch stage runs them in its
    // tree, unless grub needs the disk.
    let scratch_last = vf.final_stage().bootstrap.is_some();
    if (direct || purge || vf.budget.is_some()) && !scratch_last {
        t.insert("virt-customize");
    }
    if scratch_firmware(vf) {
        t.extend(["virt-customize", "mkfs.vfat"]);
    }
    if direct {
        // `extract_boot`/`file_boot` read the root from the disk.
        t.insert("guestfish");
        if final_kernel_file(vf).is_none() {
            t.insert("virt-copy-out");
        }
    }
    if vf.budget.is_some() {
        t.insert("virt-cat");
    }
    t.into_iter().collect()
}

/// Every host path the recipe will read, checked BEFORE a single byte is
/// fetched. Returns the whole list of what is missing, not the first one.
///
/// **The defect this closes (#1042).** `COPY` sources were resolved inside
/// `stage_ops`, which runs AFTER the base is resolved — so a path that does not
/// exist cost the cloud image (hundreds of MB) and a guest boot before anything
/// said so. Measured on the published v0.2.0, in a project generated from the
/// `django` template:
///
/// ```text
///  ✓ preparing the disk 📦 3.2s
///  ✗ 10 steps inside the guest 🔧 16.0s
///    [  15.6] Copying: ./dist/delonix-labs to /tmp/.delonix-copy-1
///    virt-customize: error: source './dist/delonix-labs' does not exist
/// ```
///
/// The ten steps were already enumerated when the download started, and every
/// `COPY` source in that list is a host path knowable at that instant. This is
/// the same discipline the engine already applies to a busy port before an
/// `--up` build: refuse on what is knowable, before paying for what is not.
///
/// `COPY --from=<stage>` is deliberately NOT here: its source lives inside a
/// disk that does not exist yet, so it cannot be judged up front, and claiming
/// otherwise would trade a late honest failure for an early wrong one.
pub(crate) fn refuse_missing_copy_sources(vf: &VmFile, context: &std::path::Path) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    for (i, stage) in vf.stages.iter().enumerate() {
        let label = stage
            .name
            .clone()
            .unwrap_or_else(|| format!("stage-{}", i + 1));
        for (n, step) in stage.steps.iter().enumerate() {
            let (kw, src) = match step {
                Step::Copy { src, .. } => ("COPY", src.as_str()),
                Step::CloudInit(p) => ("CLOUDINIT", p.as_str()),
                _ => continue,
            };
            // A traversal out of the context is refused here as well, and for
            // the same reason: it is knowable now.
            let real = super::build::safe_join(context, src)?;
            if !real.exists() {
                missing.push(super::po::tf(
                    "{kw} {src} (step {n} of {label}) — {real}",
                    &[
                        ("kw", kw),
                        ("src", src),
                        ("n", &(n + 1).to_string()),
                        ("label", &label),
                        ("real", &real.display().to_string()),
                    ],
                ));
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    // `NotFound`, not `Invalid`: the recipe is well formed and the path is not
    // there. `Invalid` answered `error[DX-1000] invalid argument` for a missing
    // file, which names the wrong thing.
    Err(Error::NotFound(super::po::tf(
        "file to copy into the image:\n  {list}\n\
         Nothing was downloaded or built — these are paths on this machine, and \
         they are checked before the base image is fetched. Produce them first \
         (a build rule of the project, e.g. `make dist`) or correct the recipe.",
        &[("list", &missing.join("\n  "))],
    )))
}

/// The cloud-config keys a baked `.cfg` must not carry, as found in `text`.
///
/// TOP-LEVEL only: a `runcmd:` nested inside a `write_files` content block is
/// text in a file being written, not a key cloud-init acts on, and flagging it
/// would train the reader to ignore the warning.
fn doomed_lists(text: &str) -> Vec<&'static str> {
    ["write_files", "runcmd"]
        .into_iter()
        .filter(|k| {
            text.lines()
                .any(|l| l.strip_prefix(k).is_some_and(|r| r.trim_end() == ":"))
        })
        .collect()
}

/// Warns when a baked cloud-config carries a list `vm create` will throw away.
///
/// `/etc/cloud/cloud.cfg.d/*.cfg` is the image's own cloud-config, and
/// `delonix vm create` ALSO generates a per-VM NoCloud seed that declares a
/// `write_files` and a `runcmd` of its own (the serial autologin). cloud-init
/// does not append the two: the seed's lists REPLACE the baked ones. Measured
/// 2026-12-05 — a generated project's image built, the guest booted, and
/// `/etc/systemd/system/<name>.service` was simply absent, because the unit
/// was declared in the baked `write_files`. A `merge_how: list(append)` on
/// either side does not change it; scalars like `hostname` do survive.
///
/// So the author gets told HERE, at build time, where the file is in front of
/// them — not at first boot, where the symptom is a VM that serves nothing and
/// says nothing. It is a warning and not a refusal: the key may be there for a
/// `vm create --seed`/`--user-data` of the operator's own, which replaces the
/// generated seed and can merge however they like.
fn warn_cloudinit_lists(vf: &VmFile, context: &std::path::Path) {
    for stage in &vf.stages {
        for step in &stage.steps {
            let src = match step {
                Step::CloudInit(p) => p.as_str(),
                Step::Copy { src, dst } if dst.starts_with("/etc/cloud/cloud.cfg.d") => {
                    src.as_str()
                }
                _ => continue,
            };
            let Ok(real) = super::build::safe_join(context, src) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&real) else {
                continue;
            };
            let found = doomed_lists(&text);
            if found.is_empty() {
                continue;
            }
            eprintln!(
                "{} {}",
                super::po::t("warning:"),
                super::po::tf(
                    "{src} declares {keys}, and `vm create`'s per-VM seed REPLACES \
                     those lists instead of appending to them — what is in them will \
                     not reach the guest. Install units and run commands in this \
                     recipe (COPY + `RUN systemctl enable`) and keep only scalars here.",
                    &[("src", src), ("keys", &found.join(" and "))]
                )
            );
        }
    }
}

/// Translates a stage's steps into `virt-customize` operations.
fn stage_ops(
    stage: &Stage,
    context: &std::path::Path,
    built: &Built,
    work_dir: &std::path::Path,
    label: &str,
) -> Result<Vec<CustomizeOp>> {
    Ok(stage_op_groups(stage, context, built, work_dir, label)?
        .into_iter()
        .flat_map(|g| g.ops)
        .collect())
}

/// Every `src` a later stage takes out of the container stage `name` with
/// `COPY --from=<name>`, each once, in the order the recipe names them.
fn copies_out_of(vf: &VmFile, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for st in &vf.stages {
        for step in &st.steps {
            if let Step::CopyFrom { stage, src, .. } = step {
                if stage == name && !out.contains(src) {
                    out.push(src.clone());
                }
            }
        }
    }
    out
}

/// A container stage's lines, in the words `delonix build` runs. The parser
/// let nothing else into the stage.
fn container_steps(stage: &Stage) -> Vec<delonix_oci::build::Step> {
    use delonix_oci::build::{RunStep, Step as Oci};
    stage
        .steps
        .iter()
        .filter_map(|s| match s {
            Step::Run(cmd) => Some(Oci::Run(RunStep {
                cmdline: cmd.clone(),
                secret_mounts: Vec::new(),
                cache_mounts: Vec::new(),
            })),
            Step::Copy { src, dst } => Some(Oci::Copy {
                src: src.clone(),
                dst: dst.clone(),
                from: None,
                chmod: None,
                chown: None,
            }),
            Step::Env { key, value } => Some(Oci::Env {
                key: key.clone(),
                val: value.clone(),
            }),
            Step::User(u) => Some(Oci::User(u.clone())),
            Step::Workdir(d) => Some(Oci::Workdir(d.clone())),
            _ => None,
        })
        .collect()
}

/// What the stages built so far leave for the ones after them.
#[derive(Debug, Default)]
pub(super) struct Built {
    /// A VM stage's disk, by the stage's name: `FROM <stage>` and
    /// `COPY --from=<stage>` read it.
    pub(super) disks: std::collections::HashMap<String, PathBuf>,
    /// What `COPY --from=<container stage> <src>` reads, by (stage, src): the
    /// file or directory, copied out of the container's tree onto this host
    /// when the container stage ended (ADR-0113 P2).
    pub(super) copied_out: std::collections::HashMap<(String, String), PathBuf>,
}

/// The operations of one line of the recipe, under the words that line was
/// written in: on the tree path (ADR-0113) each group is one cached layer and
/// one line of progress.
#[derive(Debug)]
pub(crate) struct OpGroup {
    pub(crate) label: String,
    pub(crate) ops: Vec<CustomizeOp>,
}

/// [`stage_ops`], grouped by the line each operation comes from.
pub(super) fn stage_op_groups(
    stage: &Stage,
    context: &std::path::Path,
    built: &Built,
    work_dir: &std::path::Path,
    label: &str,
) -> Result<Vec<OpGroup>> {
    let mut groups = Vec::new();
    if let Some(h) = &stage.hostname {
        groups.push(OpGroup {
            label: format!("HOSTNAME {h}"),
            ops: vec![CustomizeOp::RunCommand(format!("echo {h} > /etc/hostname"))],
        });
    }
    // Before every step: the parser already refused a SLIM after one.
    if let Some(s) = &stage.slim {
        groups.push(OpGroup {
            label: "SLIM".to_string(),
            ops: slim::slim_ops(s),
        });
    }
    for (i, step) in stage.steps.iter().enumerate() {
        let mut ops = Vec::new();
        match step {
            Step::Run(cmd) => ops.push(CustomizeOp::RunCommand(cmd.clone())),
            Step::Install(pkgs) => ops.push(slim::install_op(pkgs)),
            Step::Remove(r) => ops.extend(slim::remove_ops(r)),
            Step::Kernel(k) => ops.extend(kernel::kernel_op(k)),
            Step::Initrd(m) => ops.push(kernel::initrd_op(m)),
            Step::Workdir(_) => {
                return Err(Error::Invalid(
                    "WORKDIR is only for a container stage (FROM --container)".into(),
                ))
            }
            Step::Copy { src, dst } => {
                // Confined to the context, like the container build's `COPY`.
                // Without this a recipe could read `../../.ssh` off the machine
                // doing the build — the same traversal this repo already closed
                // for `delonix build`.
                let real = super::build::safe_join(context, src)?;
                ops.extend(copy_ops(&real, dst, i)?);
            }
            Step::CopyFrom {
                stage: from,
                src,
                dst,
            } => {
                // Out of a container stage: copied onto this host when that
                // stage ended (ADR-0113 P2).
                let out = match built.copied_out.get(&(from.clone(), src.clone())) {
                    Some(out) => out.clone(),
                    None => {
                        let disk = built.disks.get(from).ok_or_else(|| {
                            Error::Invalid(format!("COPY --from={from}: stage was not built"))
                        })?;
                        // Out of that disk, then into this one. There is no way
                        // to copy between two qcow2s directly, and going
                        // through the host is what makes the artefact
                        // independent of the stage afterwards.
                        let staging = work_dir.join(format!("{label}-copy-{i}"));
                        std::fs::create_dir_all(&staging)?;
                        super::vmimage::run_tool(
                            "virt-copy-out",
                            &[
                                "-a",
                                &disk.to_string_lossy(),
                                src,
                                &staging.to_string_lossy(),
                            ],
                        )?;
                        let base = std::path::Path::new(src).file_name().ok_or_else(|| {
                            Error::Invalid(format!("COPY --from: bad source '{src}'"))
                        })?;
                        staging.join(base)
                    }
                };
                ops.extend(copy_ops(&out, dst, i)?);
            }
            Step::Env { key, value } => ops.push(CustomizeOp::RunCommand(format!(
                "printf '%s=%s\\n' {key} {value} >> /etc/environment"
            ))),
            Step::User(name) => ops.push(CustomizeOp::RunCommand(format!(
                "id -u {name} >/dev/null 2>&1 || useradd -m -s /bin/bash {name}"
            ))),
            Step::Password { user, password } => ops.push(CustomizeOp::Password {
                user: user.clone(),
                password: password.clone(),
            }),
            Step::RootPassword(p) => ops.push(CustomizeOp::RootPassword(p.clone())),
            Step::CloudInit(p) => {
                let real = super::build::safe_join(context, p)?;
                // `/etc/cloud/cloud.cfg.d` and not the NoCloud seed: the seed is
                // per-INSTANCE and `vm create` writes its own. This is the
                // image's default, underneath it.
                //
                // The NAME has to end in `.cfg`. cloud-init reads
                // `/etc/cloud/cloud.cfg.d/*.cfg` and nothing else, and
                // `--copy-in` keeps the basename — so `CLOUDINIT
                // ./cloud-init/user-data` landed a file called `user-data`
                // that cloud-init never looked at. The directive was silent:
                // the build succeeded and the guest booted with none of the
                // configuration. So it is copied through a scratch directory
                // and renamed by the guest's own shell. (The templates' own
                // `COPY … /etc/cloud/cloud.cfg.d/99-name.cfg` was right all
                // along; this directive was the one that was wrong.)
                let name = real
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "user-data".to_string());
                if name.ends_with(".cfg") {
                    ops.push(CustomizeOp::CopyIn(
                        real,
                        "/etc/cloud/cloud.cfg.d".to_string(),
                    ));
                } else {
                    let q = super::remote::shell_quote;
                    let scratch = format!("/tmp/.delonix-cloudinit-{i}");
                    ops.push(CustomizeOp::RunCommand(format!(
                        "mkdir -p {} /etc/cloud/cloud.cfg.d",
                        q(&scratch)
                    )));
                    ops.push(CustomizeOp::CopyIn(real, scratch.clone()));
                    ops.push(CustomizeOp::RunCommand(format!(
                        "mv -f {src} /etc/cloud/cloud.cfg.d/{dst} && rmdir {s}",
                        src = q(&format!("{scratch}/{name}")),
                        dst = q(&format!("{name}.cfg")),
                        s = q(&scratch),
                    )));
                }
            }
            Step::SshKey { user, key } => {
                let expanded = expand_tilde(key);
                let material = if std::path::Path::new(&expanded).exists() {
                    std::fs::read_to_string(&expanded)
                        .map_err(|e| Error::Invalid(format!("SSHKEY {expanded}: {e}")))?
                } else {
                    key.clone()
                };
                let material = material.trim().to_string();
                if !material.starts_with("ssh-") && !material.starts_with("ecdsa-") {
                    return Err(Error::Invalid(super::po::tf(
                        "SSHKEY {key}: not a public key, and no such file — pass a path or the key itself",
                        &[("key", key)],
                    )));
                }
                ops.push(CustomizeOp::RunCommand(format!(
                    "install -d -m 700 -o {user} -g {user} /home/{user}/.ssh && \
                     printf '%s\\n' '{material}' >> /home/{user}/.ssh/authorized_keys && \
                     chown {user}:{user} /home/{user}/.ssh/authorized_keys && \
                     chmod 600 /home/{user}/.ssh/authorized_keys"
                )));
            }
        }
        groups.push(OpGroup {
            label: step_label(step),
            ops,
        });
    }
    // What INSTALL downloaded, once, after the stage's last step could still
    // have used it.
    if stage.steps.iter().any(needs_network) {
        groups.push(OpGroup {
            label: super::po::t("cleaning the package cache").to_string(),
            ops: vec![slim::package_cache_op()],
        });
    }
    // Last: only now is the set of enabled units the final one.
    let autostart = slim::autostart_ops(&stage.autostart);
    if !autostart.is_empty() {
        groups.push(OpGroup {
            label: "AUTOSTART".to_string(),
            ops: autostart,
        });
    }
    Ok(groups)
}

/// A step as the recipe wrote it, for a line of progress. A password is
/// never shown.
pub(super) fn step_label(step: &Step) -> String {
    match step {
        Step::Run(cmd) => format!("RUN {}", one_line(cmd)),
        Step::Copy { src, dst } => format!("COPY {src} {dst}"),
        Step::CopyFrom { stage, src, dst } => format!("COPY --from={stage} {src} {dst}"),
        Step::Env { key, .. } => format!("ENV {key}"),
        Step::User(u) => format!("USER {u}"),
        Step::Password { user, .. } => format!("PASSWORD {user}"),
        Step::RootPassword(_) => "ROOTPASSWORD".to_string(),
        Step::CloudInit(p) => format!("CLOUDINIT {p}"),
        Step::SshKey { user, .. } => format!("SSHKEY {user}"),
        Step::Install(p) => format!("INSTALL {}", p.join(" ")),
        Step::Remove(_) => "REMOVE".to_string(),
        Step::Kernel(k) => match &k.source {
            kernel::KernelSource::Package(p) => format!("KERNEL {p}"),
            kernel::KernelSource::File(f) => format!("KERNEL --file={f}"),
        },
        Step::Initrd(m) => format!("INITRD --modules={}", m.join(",")),
        Step::Workdir(d) => format!("WORKDIR {d}"),
    }
}

/// The first line of a command, shortened to what fits a line of progress.
fn one_line(cmd: &str) -> String {
    let first = cmd.lines().next().unwrap_or("").trim();
    let mut out: String = first.chars().take(60).collect();
    if out.len() < first.len() || cmd.lines().nth(1).is_some() {
        out.push('…');
    }
    out
}

/// `~` expansion for a path typed by a human. Only a leading `~/`; `~user` is
/// deliberately not supported (it needs passwd lookups for a case nobody hits).
fn expand_tilde(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(h) => format!("{}/{rest}", h.to_string_lossy()),
            None => p.to_string(),
        },
        None => p.to_string(),
    }
}

/// Sparsify + compress, exactly as the golden build does — the reason is the
/// same and it is not obvious: this image becomes the read-only backing file
/// of every VM made from it, so decompression speed is a runtime property, not
/// a build one. zstd over zlib for that.
/// A build's scratch directory, removed when it goes out of scope, whatever the
/// exit path. It holds every stage's disk, so a build that fails half-way must
/// not leave it behind.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(path: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn finalize(work_dir: &std::path::Path, disk: &std::path::Path, compress: bool) -> Result<PathBuf> {
    if !compress {
        return Ok(disk.to_path_buf());
    }
    if let Err(e) =
        super::vmimage::run_tool("virt-sparsify", &["--in-place", &disk.to_string_lossy()])
    {
        eprintln!(
            "{} {}",
            super::po::t("warning:"),
            super::po::tf(
                "virt-sparsify failed ({err}); compressing anyway",
                &[("err", &e.to_string())]
            )
        );
    }
    let out = work_dir.join("final.qcow2");
    super::vmimage::run_tool(
        "qemu-img",
        &[
            "convert",
            "-c",
            "-O",
            "qcow2",
            "-o",
            "compression_type=zstd",
            &disk.to_string_lossy(),
            &out.to_string_lossy(),
        ],
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Finding 8: the tools a recipe needs come off the recipe, so the build
    /// can refuse before its download. A bare `FROM` only flattens the disk.
    #[test]
    fn the_required_tools_follow_the_recipe() {
        let tools = |text: &str| required_tools(&parse(text).unwrap());
        assert_eq!(tools("FROM ubuntu:24.04\n"), ["qemu-img"]);
        assert_eq!(
            tools("FROM ubuntu:24.04\nRUN true\n"),
            ["qemu-img", "virt-customize"]
        );
        let budget = tools("FROM ubuntu:24.04\nBUDGET 1G\n");
        assert!(budget.contains(&"virt-cat"), "{budget:?}");
        assert!(budget.contains(&"virt-customize"), "{budget:?}");
        let direct = tools("FROM ubuntu:24.04\nBOOT direct\n");
        for b in ["guestfish", "virt-copy-out", "virt-customize"] {
            assert!(direct.contains(&b), "{b} missing from {direct:?}");
        }
        let two = tools(
            "FROM ubuntu:24.04 AS builder\nRUN true\nFROM ubuntu:24.04\nCOPY --from=builder /a /b\n",
        );
        assert!(two.contains(&"virt-copy-out"), "{two:?}");
        // What the build only warns about is not asked for.
        assert!(!two.contains(&"virt-sparsify"), "{two:?}");
        // FROM scratch (ADR-0113): the tree path's tools, and an appliance
        // only for what needs one — grub, and the rpm family's relabel.
        let apt = tools(
            "FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL linux-image-cloud-amd64\nBOOT direct\nRUN true\n",
        );
        for b in ["unshare", "chroot", "sfdisk", "mkfs.ext4", "debugfs"] {
            assert!(apt.contains(&b), "{b} missing from {apt:?}");
        }
        assert!(!apt.contains(&"virt-customize"), "{apt:?}");
        let rpm =
            tools("FROM scratch\nSIZE 2G\nBOOTSTRAP rocky:9\nKERNEL kernel-core\nBOOT direct\n");
        assert!(rpm.contains(&"virt-customize"), "{rpm:?}");
        let grub = tools(
            "FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL linux-image-cloud-amd64\nBOOT firmware\n",
        );
        for b in ["virt-customize", "mkfs.vfat"] {
            assert!(grub.contains(&b), "{b} missing from {grub:?}");
        }
    }

    /// `COPY` keeps the meaning a Dockerfile gives it. Each shape is the one a
    /// recipe writes: a directory to a new path, a file into a directory, and a
    /// file to a file path (the documented `COPY --from=builder /src/app
    /// /usr/local/bin/app`). Before, all three reached `--copy-in` verbatim and
    /// the first and last failed with «target … is not a directory».
    #[test]
    fn copy_keeps_the_dockerfile_meaning() {
        let ctx = tempfile::tempdir().unwrap();
        let repo = ctx.path().join("repo");
        std::fs::create_dir_all(repo.join("main")).unwrap();
        std::fs::write(repo.join("README"), "x").unwrap();
        let app = ctx.path().join("app");
        std::fs::write(&app, "bin").unwrap();

        // A directory: its contents, into a directory that is created.
        let ops = copy_ops(&repo, "/tmp/repo", 3).unwrap();
        assert!(
            matches!(&ops[0], CustomizeOp::RunCommand(c) if c == "mkdir -p '/tmp/repo'"),
            "{ops:?}"
        );
        // The last op hands what landed to root, and names each entry that
        // landed (not the directory, which may hold the guest's own files).
        assert!(
            matches!(ops.last(), Some(CustomizeOp::RunCommand(c))
                if c == "chown -R 0:0 '/tmp/repo/README' '/tmp/repo/main'"),
            "{ops:?}"
        );
        let into: Vec<_> = ops[1..ops.len() - 1]
            .iter()
            .map(|o| match o {
                CustomizeOp::CopyIn(s, d) => (
                    s.file_name().unwrap().to_string_lossy().into_owned(),
                    d.clone(),
                ),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            into,
            vec![
                ("README".into(), "/tmp/repo".into()),
                ("main".into(), "/tmp/repo".into())
            ]
        );

        // A file into a directory named with a trailing slash.
        let ops = copy_ops(&app, "/opt/bin/", 4).unwrap();
        assert!(
            matches!(&ops[1], CustomizeOp::CopyIn(s, d) if s == &app && d == "/opt/bin"),
            "{ops:?}"
        );
        assert!(
            matches!(&ops[2], CustomizeOp::RunCommand(c) if c == "chown -R 0:0 '/opt/bin/app'"),
            "{ops:?}"
        );
        assert_eq!(ops.len(), 3, "{ops:?}");

        // A file to a path: the guest decides, so a directory is never overwritten.
        let ops = copy_ops(&app, "/usr/local/bin/app", 5).unwrap();
        assert!(
            matches!(&ops[1], CustomizeOp::CopyIn(s, d) if s == &app && d == "/tmp/.delonix-copy-5"),
            "{ops:?}"
        );
        match &ops[2] {
            CustomizeOp::RunCommand(c) => {
                // Root owns it BEFORE it moves: `--copy-in` kept the host uid.
                assert!(c.starts_with("chown -R 0:0 '/tmp/.delonix-copy-5/app' && if [ -d '/usr/local/bin/app' ]; then mv -f '/tmp/.delonix-copy-5/app' '/usr/local/bin/app'/;"), "{c}");
                assert!(c.contains("else mkdir -p \"$(dirname '/usr/local/bin/app')\" && mv -f '/tmp/.delonix-copy-5/app' '/usr/local/bin/app';"), "{c}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The translation above is only worth anything if `stage_ops` USES it: a
    /// `COPY` step of a parsed recipe must reach the guest as the `mkdir` plus
    /// per-entry copy, never as the bare `--copy-in <dir> <new path>` that the
    /// tool rejects.
    #[test]
    fn a_parsed_copy_step_goes_through_the_translation() {
        let ctx = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ctx.path().join("repo")).unwrap();
        std::fs::write(ctx.path().join("repo/README"), "x").unwrap();
        let vf = parse("FROM ubuntu:24.04\nCOPY repo /tmp/repo\n").unwrap();
        let work = tempfile::tempdir().unwrap();
        let ops = stage_ops(
            vf.final_stage(),
            ctx.path(),
            &Default::default(),
            work.path(),
            "s0",
        )
        .unwrap();
        assert!(
            matches!(&ops[0], CustomizeOp::RunCommand(c) if c == "mkdir -p '/tmp/repo'"),
            "{ops:?}"
        );
        assert!(
            ops.iter().any(
                |o| matches!(o, CustomizeOp::CopyIn(s, d) if s.ends_with("repo/README") && d == "/tmp/repo")
            ),
            "{ops:?}"
        );
        assert!(
            !ops.iter()
                .any(|o| matches!(o, CustomizeOp::CopyIn(s, _) if s.ends_with("repo"))),
            "the directory itself must not be copied to a new path: {ops:?}"
        );
    }

    /// `CLOUDINIT ./cloud-init/user-data` has to arrive under a `.cfg` name.
    /// cloud-init reads `/etc/cloud/cloud.cfg.d/*.cfg` and nothing else, and
    /// `--copy-in` keeps the basename — so the directive used to land a file
    /// called `user-data` that cloud-init never read. The build succeeded and
    /// the guest booted with none of its configuration: the worst kind of
    /// failure, the silent one.
    #[test]
    fn cloudinit_lands_under_a_name_cloud_init_actually_reads() {
        let ctx = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ctx.path().join("cloud-init")).unwrap();
        std::fs::write(ctx.path().join("cloud-init/user-data"), "#cloud-config\n").unwrap();
        let vf = parse("FROM ubuntu:24.04\nCLOUDINIT ./cloud-init/user-data\n").unwrap();
        let work = tempfile::tempdir().unwrap();
        let ops = stage_ops(
            vf.final_stage(),
            ctx.path(),
            &Default::default(),
            work.path(),
            "s0",
        )
        .unwrap();
        // Never straight into cloud.cfg.d: that is what kept the basename.
        assert!(
            !ops.iter()
                .any(|o| matches!(o, CustomizeOp::CopyIn(_, d) if d == "/etc/cloud/cloud.cfg.d")),
            "{ops:?}"
        );
        let renamed = ops.iter().any(|o| match o {
            CustomizeOp::RunCommand(c) => {
                c.contains("mv -f") && c.contains("/etc/cloud/cloud.cfg.d/'user-data.cfg'")
            }
            _ => false,
        });
        assert!(renamed, "the guest renames it to *.cfg: {ops:?}");
    }

    /// A file already named `*.cfg` needs no rename, and must not grow a
    /// second suffix.
    #[test]
    fn cloudinit_leaves_a_cfg_name_alone() {
        let ctx = tempfile::tempdir().unwrap();
        std::fs::write(ctx.path().join("99-app.cfg"), "#cloud-config\n").unwrap();
        let vf = parse("FROM ubuntu:24.04\nCLOUDINIT ./99-app.cfg\n").unwrap();
        let work = tempfile::tempdir().unwrap();
        let ops = stage_ops(
            vf.final_stage(),
            ctx.path(),
            &Default::default(),
            work.path(),
            "s0",
        )
        .unwrap();
        assert!(
            ops.iter().any(
                |o| matches!(o, CustomizeOp::CopyIn(s, d) if s.ends_with("99-app.cfg") && d == "/etc/cloud/cloud.cfg.d")
            ),
            "{ops:?}"
        );
        assert!(
            !ops.iter()
                .any(|o| matches!(o, CustomizeOp::RunCommand(c) if c.contains(".cfg.cfg"))),
            "{ops:?}"
        );
    }

    /// Every `Vmfile` shipped under `images/` parses, and every file it `COPY`s
    /// is next to it.
    ///
    /// The sibling test over `vm.yaml` (`every_shipped_recipe_is_valid_and_complete`)
    /// proves the recipe names a Vmfile; nothing read that Vmfile. A `COPY` of a
    /// file nobody shipped fails after the base has already been pulled and the
    /// packages installed -- minutes into a build, for a typo.
    #[test]
    fn every_shipped_vmfile_parses_and_its_copies_exist() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
        let mut seen = 0usize;
        for entry in std::fs::read_dir(&root).expect("images/ exists") {
            let dir = entry.unwrap().path();
            let f = dir.join("Vmfile");
            if !f.is_file() {
                continue;
            }
            seen += 1;
            let text = std::fs::read_to_string(&f).unwrap();
            let vf = parse(&text).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
            assert!(!vf.stages.is_empty(), "{}: no stage", f.display());
            for stage in &vf.stages {
                for step in &stage.steps {
                    // `Step::CopyFrom` names another stage, not a file here.
                    if let Step::Copy { src, .. } = step {
                        assert!(
                            dir.join(src).exists(),
                            "{}: COPY {src} -- no such file next to the Vmfile",
                            f.display()
                        );
                    }
                }
            }
        }
        assert!(seen >= 2, "only {seen} shipped Vmfile(s) were read");
    }

    #[test]
    fn parses_the_scaffold_we_write() {
        // The scaffold is documentation people actually run — if it does not
        // parse, someone's first contact with the feature is an error.
        let vf = parse(&scaffold("demo")).expect("the scaffold must parse");
        assert_eq!(vf.stages.len(), 1);
        assert_eq!(vf.final_stage().from, "ubuntu:24.04");
        assert_eq!(vf.final_stage().size.as_deref(), Some("20G"));
        assert_eq!(vf.vcpus, Some(2));
        assert_eq!(vf.memory.as_deref(), Some("2G"));
    }

    #[test]
    fn multi_stage_with_copy_from() {
        let vf = parse(
            "FROM ubuntu:24.04 AS builder\n\
             RUN make\n\
             FROM debian:bookworm\n\
             COPY --from=builder /src/app /usr/local/bin/app\n",
        )
        .unwrap();
        assert_eq!(vf.stages.len(), 2);
        assert_eq!(vf.stages[0].name.as_deref(), Some("builder"));
        assert_eq!(
            vf.final_stage().steps[0],
            Step::CopyFrom {
                stage: "builder".into(),
                src: "/src/app".into(),
                dst: "/usr/local/bin/app".into()
            }
        );
    }

    #[test]
    fn copy_from_a_nonexistent_stage_is_an_error() {
        // Without this, the mistake shows up as an empty copy in an image that
        // boots anyway — discovered much later and far from here.
        let e = parse("FROM ubuntu:24.04\nCOPY --from=nada /a /b\n").unwrap_err();
        assert!(
            e.to_string().contains("no earlier stage named 'nada'"),
            "{e}"
        );
    }

    #[test]
    fn hypervisor_normalizes_alias_and_refuses_unknown() {
        let vf = parse("FROM ubuntu:24.04\nHYPERVISOR ch\n").unwrap();
        assert_eq!(vf.backend.as_deref(), Some("cloud-hypervisor"));

        let vf = parse("FROM ubuntu:24.04\nHYPERVISOR KVM\n").unwrap();
        assert_eq!(vf.backend.as_deref(), Some("libvirt"));

        let e = parse("FROM ubuntu:24.04\nHYPERVISOR hyperv\n").unwrap_err();
        assert!(e.to_string().contains("unknown VM backend"), "{e}");
    }

    #[test]
    fn unknown_instruction_fails_closed() {
        let e = parse("FROM ubuntu:24.04\nENTRYPOINT /bin/sh\n").unwrap_err();
        assert!(e.to_string().contains("unknown instruction"), "{e}");
        // And it says which ones are valid, instead of telling you to go read
        // the documentation.
        assert!(e.to_string().contains("CLOUDINIT"), "{e}");
    }

    #[test]
    fn instruction_before_from_is_an_error() {
        let e = parse("RUN echo oi\nFROM ubuntu:24.04\n").unwrap_err();
        assert!(e.to_string().contains("before any FROM"), "{e}");
    }

    #[test]
    fn a_failed_build_leaves_no_scratch_dir_behind() {
        // A step that fails returns through `?`; the stage disks it already
        // wrote must go with it, not stay in /tmp (2.5 GiB per failed wazuh
        // build, measured 2026-12-16).
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("delonix-vmfile-test");
        let failing_build = |dir: PathBuf| -> Result<()> {
            let scratch = ScratchDir::new(dir)?;
            std::fs::write(scratch.path().join("stage-1.qcow2"), b"disk")?;
            Err(Error::Invalid("a step failed".into()))
        };
        assert!(failing_build(dir.clone()).is_err());
        assert!(!dir.exists(), "the scratch dir outlived a failed build");
    }

    #[test]
    fn line_continuation_and_comments() {
        let vf = parse(
            "# comment\n\
             FROM ubuntu:24.04\n\
             \n\
             RUN apt-get install -y \\\n\
                 nginx \\\n\
                 curl\n",
        )
        .unwrap();
        assert_eq!(
            vf.final_stage().steps[0],
            Step::Run("apt-get install -y nginx curl".into())
        );
    }

    #[test]
    fn hash_inside_a_run_is_not_a_comment() {
        // `sed -i 's/#foo/bar/'` is ordinary shell. Cutting at the first `#`
        // mutilated the command silently.
        let vf =
            parse("FROM ubuntu:24.04\nRUN sed -i 's/#PermitRoot/PermitRoot/' /etc/ssh\n").unwrap();
        assert_eq!(
            vf.final_stage().steps[0],
            Step::Run("sed -i 's/#PermitRoot/PermitRoot/' /etc/ssh".into())
        );
    }

    #[test]
    fn classify_base_distinguishes_the_three_forms() {
        assert_eq!(
            classify_base("ubuntu:24.04"),
            Base::Distro {
                distro: "ubuntu".into(),
                release: "24.04".into()
            }
        );
        assert_eq!(
            classify_base("https://x/y.qcow2"),
            Base::Url("https://x/y.qcow2".into())
        );
        // A local tag WITH a colon is not an unknown distro — it is the most
        // common form of all, and treating it as a distro would turn a good
        // reference into an error.
        assert_eq!(
            classify_base("my-image:1.0"),
            Base::Local("my-image:1.0".into())
        );
        assert_eq!(classify_base("golden"), Base::Local("golden".into()));
    }

    #[test]
    fn lowercase_as_also_names_the_stage() {
        let vf = parse("FROM ubuntu:24.04 as builder\nRUN true\nFROM debian:bookworm\n").unwrap();
        assert_eq!(vf.stages[0].name.as_deref(), Some("builder"));
    }

    #[test]
    fn env_password_and_label_require_the_right_form() {
        assert!(parse("FROM ubuntu:24.04\nENV SEM_IGUAL\n").is_err());
        assert!(parse("FROM ubuntu:24.04\nPASSWORD semdoispontos\n").is_err());
        assert!(parse("FROM ubuntu:24.04\nLABEL semigual\n").is_err());
        assert!(parse("FROM ubuntu:24.04\nVCPUS muitos\n").is_err());
    }

    fn run_cmds(ops: &[CustomizeOp]) -> Vec<String> {
        ops.iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    fn ops_of(text: &str) -> Vec<String> {
        let vf = parse(text).unwrap();
        let work = tempfile::tempdir().unwrap();
        run_cmds(
            &stage_ops(
                vf.final_stage(),
                std::path::Path::new("."),
                &Default::default(),
                work.path(),
                "s0",
            )
            .unwrap(),
        )
    }

    /// The samba recipe from the design discussion, minus the directives that
    /// are not implemented yet: everything here must parse into the stage.
    #[test]
    fn the_slim_directives_parse_into_the_stage() {
        let vf = parse(
            "FROM debian:trixie\n\
             SIZE 4G\n\
             HOSTNAME samba\n\
             SLIM --docs=off --locales=pt,en --recommends=off\n\
             INSTALL samba \\\n  openssh-server\n\
             REMOVE --services=nmbd,samba-ad-dc --paths=/usr/share/samba/setup\n\
             AUTOSTART --only smbd ssh\n\
             AUTOSTART fstrim.timer\n\
             BUDGET 450M\n",
        )
        .unwrap();
        let st = vf.final_stage();
        assert_eq!(st.slim.as_ref().unwrap().docs, Some(false));
        assert_eq!(
            st.steps[0],
            Step::Install(vec!["samba".into(), "openssh-server".into()])
        );
        assert!(matches!(&st.steps[1], Step::Remove(r) if r.services == ["nmbd", "samba-ad-dc"]));
        assert!(st.autostart.only);
        assert_eq!(
            st.autostart.units,
            vec!["smbd.service", "ssh.service", "fstrim.timer"]
        );
        assert_eq!(vf.budget, Some(450 << 20));
    }

    #[test]
    fn slim_after_a_step_or_twice_is_refused() {
        let e = parse("FROM debian:trixie\nRUN true\nSLIM --docs=off\n").unwrap_err();
        assert!(e.to_string().contains("VMfile:3"), "{e}");
        assert!(parse("FROM debian:trixie\nSLIM --docs=off\nSLIM --recommends=off\n").is_err());
        // SIZE/HOSTNAME are stage properties, not steps: SLIM after them is fine.
        assert!(parse("FROM debian:trixie\nSIZE 4G\nHOSTNAME h\nSLIM --docs=off\n").is_ok());
        // Each stage has its own SLIM.
        assert!(
            parse("FROM debian:trixie AS a\nSLIM --docs=off\nFROM a\nSLIM --docs=off\n").is_ok()
        );
    }

    #[test]
    fn autostart_and_remove_services_contradiction_is_refused_in_either_order() {
        let a = parse("FROM debian:trixie\nAUTOSTART nmbd\nREMOVE --services=nmbd\n").unwrap_err();
        assert!(a.to_string().contains("VMfile:3"), "{a}");
        let b = parse("FROM debian:trixie\nREMOVE --services=nmbd\nAUTOSTART nmbd.service\n")
            .unwrap_err();
        assert!(b.to_string().contains("VMfile:3"), "{b}");
        // Different stages do not see each other.
        assert!(
            parse("FROM debian:trixie AS a\nREMOVE --services=nmbd\nFROM a\nAUTOSTART nmbd\n")
                .is_ok()
        );
    }

    /// The order the guest sees: SLIM before every step, steps in place, the
    /// package cache after the last step, AUTOSTART last.
    #[test]
    fn stage_ops_order_slim_steps_cache_autostart() {
        let c = ops_of(
            "FROM debian:trixie\n\
             HOSTNAME samba\n\
             SLIM --recommends=off\n\
             INSTALL samba\n\
             RUN echo between\n\
             REMOVE --packages=samba-ad-provision\n\
             AUTOSTART --only smbd\n",
        );
        let at = |needle: &str| {
            c.iter()
                .position(|x| x.contains(needle))
                .unwrap_or_else(|| panic!("no op with {needle}: {c:#?}"))
        };
        assert!(at("/etc/hostname") < at("Install-Recommends"));
        assert!(at("Install-Recommends") < at("apt-get install -y -q samba"));
        assert!(at("apt-get install -y -q samba") < at("echo between"));
        assert!(at("echo between") < at("apt-get purge -y samba-ad-provision"));
        assert!(at("apt-get purge -y samba-ad-provision") < at("rm -rf /var/lib/apt/lists/*"));
        assert!(at("rm -rf /var/lib/apt/lists/*") < at("systemctl enable smbd.service"));
        assert!(at("systemctl enable smbd.service") < at("--state=enabled"));
        assert_eq!(at("--state=enabled"), c.len() - 1);
    }

    /// The final stage of a parsed Vmfile resets its identity, then measures;
    /// a vm.yaml-built VmFile (reset off — its own cleanup: decides) only
    /// measures; an untouched stage gets nothing unless a BUDGET needs it.
    #[test]
    fn the_final_stage_resets_identity_then_measures() {
        let vf = parse("FROM debian:trixie\nRUN true\n").unwrap();
        assert!(vf.reset_identity);
        let mut ops = vec![CustomizeOp::RunCommand("true".into())];
        assert!(final_stage_tail(&vf, &mut ops));
        let c = run_cmds(&ops);
        let at = |n: &str| {
            c.iter()
                .position(|x| x.contains(n))
                .unwrap_or_else(|| panic!("{n}: {c:#?}"))
        };
        assert!(at("truncate -s 0 /etc/machine-id") < at(slim::FOOTPRINT_PATH));
        assert!(at("rm -f /etc/ssh/ssh_host_*") < at(slim::FOOTPRINT_PATH));

        let from_yaml = VmFile {
            reset_identity: false,
            ..vf.clone()
        };
        let mut ops = vec![CustomizeOp::RunCommand("true".into())];
        final_stage_tail(&from_yaml, &mut ops);
        assert!(!run_cmds(&ops).iter().any(|x| x.contains("machine-id")));

        let mut none = Vec::new();
        assert!(
            !final_stage_tail(&vf, &mut none),
            "nothing to customize, no budget"
        );
        assert!(none.is_empty());
        let budgeted = VmFile {
            budget: Some(1 << 30),
            ..vf
        };
        let mut only_measure = Vec::new();
        assert!(final_stage_tail(&budgeted, &mut only_measure));
        assert_eq!(
            only_measure.len(),
            1,
            "a budget measures, but resets nothing it did not touch"
        );
    }

    #[test]
    fn kernel_and_initrd_parse_in_order_once_per_stage() {
        let vf = parse(
            "FROM debian:trixie\nKERNEL linux-image-cloud-amd64 --purge-others\nINITRD --modules=virtio_blk,ext4\n",
        )
        .unwrap();
        let st = vf.final_stage();
        assert!(matches!(&st.steps[0], Step::Kernel(k) if k.purge_others));
        assert!(matches!(&st.steps[1], Step::Initrd(m) if m == &["virtio_blk", "ext4"]));
        // INITRD alone rebuilds the base kernel's initrd.
        assert!(parse("FROM debian:trixie\nINITRD --modules=ext4\n").is_ok());
        let e = parse("FROM debian:trixie\nINITRD --modules=ext4\nKERNEL k\n").unwrap_err();
        assert!(
            e.to_string().contains("VMfile:3") && e.to_string().contains("after INITRD"),
            "{e}"
        );
        assert!(parse("FROM debian:trixie\nKERNEL a\nKERNEL b\n").is_err());
        assert!(parse("FROM debian:trixie\nINITRD --modules=a\nINITRD --modules=b\n").is_err());
        // Each stage has its own.
        assert!(parse("FROM debian:trixie AS a\nKERNEL k\nFROM a\nKERNEL k\n").is_ok());
    }

    /// Operations after the recipe ride the tree path, so a recipe whose last
    /// stage is not `FROM scratch` cannot take them: refused before any work.
    /// ADR-0126 D-P3 d: an image `FROM ubuntu:24.04` inherits the distro and
    /// release of the official base it was built on, and only that one.
    #[test]
    fn a_distro_from_inherits_the_official_base_it_was_built_on() {
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        assert!(
            official_base_meta(&store, "ubuntu:24.04").is_none(),
            "no base in the store: a cloud-image build inherits nothing"
        );
        store
            .save(&super::super::vmimage::VmImage {
                name: "delonix-vm-base:ubuntu-24.04".into(),
                tag: "ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04".into(),
                distro: Some("ubuntu".into()),
                ubuntu_release: Some("24.04".into()),
                kernel_version: Some("6.8.0-155-generic".into()),
                ..Default::default()
            })
            .unwrap();
        let m = official_base_meta(&store, "ubuntu:24.04").unwrap();
        assert_eq!(m.distro.as_deref(), Some("ubuntu"));
        assert_eq!(m.ubuntu_release.as_deref(), Some("24.04"));
        assert!(
            official_base_meta(&store, "ubuntu:26.04").is_none(),
            "another release"
        );
        assert!(
            official_base_meta(&store, "debian:trixie").is_none(),
            "another distro"
        );
        assert!(
            official_base_meta(&store, "https://example.invalid/x.img").is_none(),
            "a URL names no official base"
        );
    }

    #[test]
    fn operations_after_the_recipe_need_a_scratch_last_stage() {
        let vf = parse("FROM debian:trixie\nRUN true\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        let extra = [OpGroup {
            label: "RUN true".into(),
            ops: vec![CustomizeOp::RunCommand("true".into())],
        }];
        let e = build_parsed_with(
            &store,
            &vf,
            root.path(),
            "t:1",
            BuildOpts::new(false, true),
            &extra,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("only on a FROM scratch last stage"), "{e}");
    }

    /// KERNEL installs, so it needs the network like INSTALL, and leaves no
    /// package cache behind.
    #[test]
    fn kernel_needs_the_network_and_cleans_the_cache() {
        let vf = parse("FROM debian:trixie\nKERNEL linux-image-cloud-amd64\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        let e = build_parsed(
            &store,
            &vf,
            root.path(),
            "t:1",
            BuildOpts::new(false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("INSTALL and KERNEL need the network"), "{e}");
        let c =
            ops_of("FROM debian:trixie\nKERNEL linux-image-cloud-amd64\nINITRD --modules=ext4\n");
        let at = |n: &str| {
            c.iter()
                .position(|x| x.contains(n))
                .unwrap_or_else(|| panic!("{n}: {c:#?}"))
        };
        assert!(at("apt-get install -y -q linux-image-cloud-amd64") < at("update-initramfs"));
        assert!(at("update-initramfs") < at("rm -rf /var/lib/apt/lists/*"));
    }

    /// `KERNEL --file=`: final stage only, implies `BOOT direct`, refuses
    /// `BOOT firmware` and `INITRD`, and needs no network.
    #[test]
    fn a_file_kernel_boots_directly_from_the_final_stage_with_no_initrd() {
        let vf =
            parse("FROM debian:trixie\nKERNEL --file=kernels/bzImage --purge-others\n").unwrap();
        assert_eq!(
            vf.boot,
            Some(BootSpec {
                direct: true,
                ..Default::default()
            }),
            "implied"
        );
        assert_eq!(final_kernel_file(&vf), Some("kernels/bzImage"));
        assert!(!vf.final_stage().steps.iter().any(needs_network));
        let c = ops_of("FROM debian:trixie\nKERNEL --file=kernels/bzImage --purge-others\n");
        assert!(
            c.iter().any(|x| x.contains("apt-get purge -y $pkgs")),
            "{c:#?}"
        );
        assert!(
            !c.iter().any(|x| x.contains("rm -rf /var/lib/apt/lists/*")),
            "nothing was downloaded: {c:#?}"
        );

        // An explicit BOOT direct keeps its cmdline, in either order.
        let vf =
            parse("FROM debian:trixie\nBOOT direct --cmdline=quiet\nKERNEL --file=bz\n").unwrap();
        assert_eq!(vf.boot.unwrap().cmdline.as_deref(), Some("quiet"));

        for (recipe, why) in [
            (
                "FROM debian:trixie\nKERNEL --file=bz\nBOOT firmware\n",
                "BOOT firmware contradicts",
            ),
            (
                "FROM debian:trixie\nBOOT firmware\nKERNEL --file=bz\n",
                "BOOT firmware contradicts",
            ),
            (
                "FROM debian:trixie\nKERNEL --file=bz\nINITRD --modules=ext4\n",
                "no initrd",
            ),
            (
                "FROM debian:trixie AS a\nKERNEL --file=bz\nFROM a\nRUN true\n",
                "final stage",
            ),
        ] {
            let e = parse(recipe).unwrap_err().to_string();
            assert!(e.contains(why), "{recipe:?}: {e}");
        }
    }

    /// The file is confined to the context and recognised BEFORE any disk
    /// work: a build with a bad `--file` fails without downloading a base.
    #[test]
    fn a_file_kernel_is_checked_before_any_disk_work() {
        let ctx = tempfile::tempdir().unwrap();
        std::fs::write(ctx.path().join("notes.txt"), b"not a kernel").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        for (file, why) in [
            ("notes.txt", "neither a bzImage nor"),
            ("missing", "cannot read"),
            ("../../etc/passwd", "escapes the allowed directory"),
        ] {
            let vf = parse(&format!(
                "FROM https://example.invalid/never-fetched.qcow2\nKERNEL --file={file}\n"
            ))
            .unwrap();
            let e = build_parsed(&store, &vf, ctx.path(), "t:1", BuildOpts::new(false, false))
                .unwrap_err()
                .to_string();
            assert!(e.contains(why), "{file}: {e}");
            assert!(!e.contains("example.invalid"), "no base was fetched: {e}");
        }
    }

    #[test]
    fn boot_is_an_image_property_given_once_and_holds_the_kernel() {
        let vf =
            parse("FROM debian:trixie\nRUN true\nBOOT direct --cmdline=\"console=ttyS0 quiet\"\n")
                .unwrap();
        assert!(vf.boot.as_ref().unwrap().direct);
        assert!(parse("FROM debian:trixie\nBOOT direct\nBOOT firmware\n").is_err());
        let mut ops = vec![CustomizeOp::RunCommand("true".into())];
        final_stage_tail(&vf, &mut ops);
        let c = run_cmds(&ops);
        let at = |n: &str| {
            c.iter()
                .position(|x| x.contains(n))
                .unwrap_or_else(|| panic!("{n}: {c:#?}"))
        };
        assert!(at("apt-mark hold") < at("truncate -s 0 /etc/machine-id"));
        // BOOT firmware holds nothing.
        let fw = parse("FROM debian:trixie\nRUN true\nBOOT firmware\n").unwrap();
        let mut ops = vec![CustomizeOp::RunCommand("true".into())];
        final_stage_tail(&fw, &mut ops);
        assert!(!run_cmds(&ops).iter().any(|x| x.contains("apt-mark hold")));
    }

    /// ADR-0126 D1: a recipe on a `BOOT firmware` base says no `BOOT`, and its
    /// disk still gets grub, with the base's cmdline, before the measurement.
    #[test]
    fn a_recipe_on_a_firmware_base_writes_grub_on_its_own_disk() {
        let vf = parse("FROM delonix-vm-base:ubuntu-24.04\nRUN true\nBUDGET 4G\n").unwrap();
        let mut ops = Vec::new();
        final_stage_tail(&vf, &mut ops);
        assert!(
            !run_cmds(&ops).iter().any(|x| x.contains("grub-mkconfig")),
            "the recipe alone says nothing of grub"
        );
        let mut ops = Vec::new();
        assert!(final_stage_tail_with(&vf, Some(Some("quiet")), &mut ops));
        let c = run_cmds(&ops);
        let at = |n: &str| {
            c.iter()
                .position(|x| x.contains(n))
                .unwrap_or_else(|| panic!("{n}: {c:#?}"))
        };
        assert!(c[at("grub-mkconfig")].contains("console=ttyS0,115200n8 quiet"));
        assert!(at("grub-mkconfig") < at("du "), "{c:#?}");
    }

    #[test]
    fn purge_bootloader_runs_before_the_measurement_and_only_when_asked() {
        let vf = parse("FROM debian:trixie\nRUN true\nBOOT direct --purge-bootloader\n").unwrap();
        assert!(vf.boot.as_ref().unwrap().purge_bootloader);
        let mut ops = vec![CustomizeOp::RunCommand("true".into())];
        assert!(final_stage_tail(&vf, &mut ops));
        let c = run_cmds(&ops);
        let at = |n: &str| {
            c.iter()
                .position(|x| x.contains(n))
                .unwrap_or_else(|| panic!("{n}: {c:#?}"))
        };
        assert!(at("apt-mark hold") < at("--allow-remove-essential"));
        assert!(at("--allow-remove-essential") < at("truncate -s 0 /etc/machine-id"));
        assert!(at("truncate -s 0 /etc/machine-id") < at(slim::FOOTPRINT_PATH));
        // BOOT direct alone keeps the bootloader (ADR-0103).
        let keep = parse("FROM debian:trixie\nRUN true\nBOOT direct\n").unwrap();
        let mut ops = vec![CustomizeOp::RunCommand("true".into())];
        final_stage_tail(&keep, &mut ops);
        assert!(!run_cmds(&ops)
            .iter()
            .any(|x| x.contains("--allow-remove-essential")));
        assert!(parse("FROM debian:trixie\nBOOT firmware --purge-bootloader\n").is_err());
    }

    /// `FROM scratch` + `BOOT firmware`: accepted, and only then does the
    /// final stage end with grub; `BOOT direct` and an image `FROM` a base do
    /// not get one.
    #[test]
    fn a_scratch_image_with_firmware_boot_gets_a_bootloader() {
        let tail = |text: &str| {
            let vf = parse(text).unwrap();
            let mut ops = Vec::new();
            final_stage_tail(&vf, &mut ops);
            ops.iter()
                .any(|o| matches!(o, CustomizeOp::RunCommand(c) if c.contains("grub-install --target=i386-pc")))
        };
        let scratch =
            "FROM scratch\nSIZE 3G\nBOOTSTRAP debian:trixie\nKERNEL linux-image-cloud-amd64\n";
        assert!(tail(&format!("{scratch}BOOT firmware\n")));
        assert!(!tail(&format!("{scratch}BOOT direct\n")));
        assert!(!tail("FROM debian:trixie\nRUN true\nBOOT firmware\n"));
    }

    /// `FROM scratch` + `BOOTSTRAP` (ADR-0110): what it needs, and where it
    /// cannot go — every refusal names its reason.
    #[test]
    fn from_scratch_needs_bootstrap_size_kernel_and_a_direct_boot() {
        let ok = "FROM scratch\nSIZE 2G\nSLIM --docs=off\nBOOTSTRAP debian:trixie --include=samba\n\
                  KERNEL linux-image-cloud-amd64\nINITRD --modules=virtio_blk,ext4\nBOOT direct\nINSTALL curl\n";
        let vf = parse(ok).unwrap();
        let st = vf.final_stage();
        assert_eq!(st.from, SCRATCH);
        let b = st.bootstrap.as_ref().unwrap();
        assert_eq!(b.release.reference, "debian:trixie");
        assert_eq!(b.include, vec!["samba"]);
        assert!(
            matches!(st.steps[0], Step::Kernel(_)),
            "BOOTSTRAP is not a step"
        );
        // SLIM after BOOTSTRAP is fine: neither is a step.
        assert!(parse(&ok.replace(
            "SLIM --docs=off\nBOOTSTRAP debian:trixie --include=samba\n",
            "BOOTSTRAP debian:trixie\nSLIM --docs=off\n"
        ))
        .is_ok());
        // A KERNEL --file= implies the direct boot.
        assert!(
            parse("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL --file=bzImage\n")
                .is_ok()
        );

        for (text, why) in [
            ("FROM scratch\nSIZE 2G\nKERNEL k\nBOOT direct\n", "needs BOOTSTRAP"),
            ("FROM scratch\nBOOTSTRAP debian:trixie\nKERNEL k\nBOOT direct\n", "needs SIZE"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nBOOT direct\n", "needs a KERNEL"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL k\n", "needs a BOOT"),
            ("FROM scratch\nSIZE 2G\nRUN true\nBOOTSTRAP debian:trixie\n", "before every step"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nBOOTSTRAP debian:trixie\n", "given twice"),
            ("FROM debian:trixie\nBOOTSTRAP debian:trixie\n", "needs FROM scratch"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:bullseye\n", "no floor has been booted"),
            ("FROM scratch AS b\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL k\nFROM debian:trixie\nBOOT direct\n", "final stage"),
        ] {
            let e = parse(text).unwrap_err().to_string();
            assert!(e.contains(why), "{text:?}: {e}");
        }
    }

    #[test]
    fn bootstrap_is_refused_without_network_before_any_disk_work() {
        let vf =
            parse("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL --file=k\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        let e = build_parsed(
            &store,
            &vf,
            root.path(),
            "t:1",
            BuildOpts::new(false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("BOOTSTRAP needs the network"), "{e}");
    }

    #[test]
    fn from_scratch_needs_bootstrap_size_a_kernel_and_a_direct_boot() {
        let ok = "FROM scratch\nSIZE 2G\nSLIM --docs=off\nBOOTSTRAP debian:trixie --include=curl\n\
                  KERNEL linux-image-cloud-amd64\nBOOT direct\nINSTALL samba\n";
        let vf = parse(ok).unwrap();
        let st = vf.final_stage();
        assert_eq!(st.from, SCRATCH);
        let b = st.bootstrap.as_ref().unwrap();
        assert_eq!(b.release.reference, "debian:trixie");
        assert_eq!(b.include, vec!["curl"]);
        assert!(
            matches!(st.steps[0], Step::Kernel(_)),
            "BOOTSTRAP is not a step"
        );
        // KERNEL --file= implies the direct boot, as anywhere else.
        assert!(
            parse("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL --file=bzImage\n")
                .is_ok()
        );

        for (text, why) in [
            ("FROM scratch\nSIZE 2G\nKERNEL k\nBOOT direct\n", "needs BOOTSTRAP"),
            ("FROM scratch\nBOOTSTRAP debian:trixie\nKERNEL k\nBOOT direct\n", "needs SIZE"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nBOOT direct\n", "needs a KERNEL"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL k\n", "needs a BOOT"),
            ("FROM debian:trixie\nBOOTSTRAP debian:trixie\n", "needs FROM scratch"),
            ("FROM scratch\nSIZE 2G\nRUN true\nBOOTSTRAP debian:trixie\n", "before every step"),
            ("FROM scratch\nBOOTSTRAP debian:trixie\nBOOTSTRAP debian:trixie\n", "twice"),
            ("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:bullseye\n", "no floor has been booted"),
            ("FROM scratch AS a\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL k\nFROM a\nBOOT direct\n", "final stage"),
        ] {
            let e = parse(text).unwrap_err().to_string();
            assert!(e.contains(why), "{text:?}: {e}");
        }
    }

    #[test]
    fn bootstrap_without_network_is_refused_before_any_disk_work() {
        let vf = parse("FROM scratch\nSIZE 2G\nBOOTSTRAP debian:trixie\nKERNEL --file=bzImage\n")
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        let e = build_parsed(
            &store,
            &vf,
            root.path(),
            "t:1",
            BuildOpts::new(false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("BOOTSTRAP needs the network"), "{e}");
    }

    #[test]
    fn partition_numbers_come_from_guestfish_part_list() {
        let list = "[0] = {\n  part_num: 14\n  part_start: 1048576\n}\n[1] = {\n  part_num: 15\n}\n[2] = {\n  part_num: 1\n}";
        assert_eq!(partition_numbers(list), vec![14, 15, 1]);
        assert!(partition_numbers("").is_empty());
    }

    #[test]
    fn no_install_means_no_cache_cleanup() {
        let c = ops_of("FROM debian:trixie\nRUN true\n");
        assert_eq!(c, vec!["true".to_string()]);
    }

    #[test]
    fn install_without_network_is_refused_before_any_disk_work() {
        let vf = parse("FROM debian:trixie\nINSTALL samba\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(root.path()).unwrap();
        let e = build_parsed(
            &store,
            &vf,
            root.path(),
            "t:1",
            BuildOpts::new(false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("INSTALL and KERNEL need the network"), "{e}");
        assert!(
            store.get("t:1").is_err(),
            "nothing may be registered by a refused build"
        );
    }

    #[test]
    fn both_spellings_are_found_and_both_at_once_is_ambiguous() {
        let d = tempfile::tempdir().unwrap();
        assert!(find_vmfile(d.path()).unwrap().is_none());

        std::fs::write(d.path().join("VMfile"), "FROM x\n").unwrap();
        assert_eq!(
            find_vmfile(d.path()).unwrap(),
            Some(d.path().join("VMfile"))
        );

        std::fs::write(d.path().join("Vmfile"), "FROM y\n").unwrap();
        let e = find_vmfile(d.path()).unwrap_err().to_string();
        assert!(e.contains("Vmfile") && e.contains("VMfile"), "{e}");

        std::fs::remove_file(d.path().join("VMfile")).unwrap();
        assert_eq!(
            find_vmfile(d.path()).unwrap(),
            Some(d.path().join("Vmfile"))
        );

        // A directory with the name is not a recipe.
        let e2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(e2.path().join("Vmfile")).unwrap();
        assert!(find_vmfile(e2.path()).unwrap().is_none());
    }

    /// The recipe P2 of ADR-0113 is for: compile in a container, ship the
    /// binary in a scratch image.
    const CONTAINER_RECIPE: &str = "\
FROM --container docker.io/library/golang:1.23 AS build
WORKDIR /src
COPY . .
ENV CGO_ENABLED=0
RUN go build -o /out/app .
USER nobody

FROM scratch
SIZE 4G
BOOTSTRAP debian:trixie
KERNEL linux-image-cloud-amd64
COPY --from=build /out/app /usr/local/bin/app
COPY --from=build /out/app /usr/local/bin/app-again
BOOT direct
";

    /// `FROM --container` makes a container stage, which keeps its lines in
    /// order and in `delonix build`'s words; the stage after it is a VM.
    #[test]
    fn a_container_stage_is_parsed_and_translated_for_delonix_build() {
        use delonix_oci::build::Step as Oci;
        let vf = parse(CONTAINER_RECIPE).unwrap();
        let c = &vf.stages[0];
        assert!(c.container);
        assert_eq!(c.from, "docker.io/library/golang:1.23");
        assert_eq!(c.name.as_deref(), Some("build"));
        assert!(!vf.final_stage().container);
        assert_eq!(vf.final_stage().from, SCRATCH);

        let steps = container_steps(c);
        assert_eq!(steps.len(), 5);
        assert!(matches!(&steps[0], Oci::Workdir(d) if d == "/src"));
        assert!(
            matches!(&steps[1], Oci::Copy { src, dst, from: None, chmod: None, chown: None } if src == "." && dst == ".")
        );
        assert!(matches!(&steps[2], Oci::Env { key, val } if key == "CGO_ENABLED" && val == "0"));
        assert!(matches!(&steps[3], Oci::Run(r) if r.cmdline == "go build -o /out/app ."));
        assert!(matches!(&steps[4], Oci::User(u) if u == "nobody"));

        // Each source once, in the order the recipe names it.
        assert_eq!(copies_out_of(&vf, "build"), vec!["/out/app".to_string()]);
        assert!(copies_out_of(&vf, "other").is_empty());
    }

    /// A container stage needs no VM tool, and copying out of it needs no
    /// `virt-copy-out`: the copy runs in its tree.
    #[test]
    fn a_container_stage_needs_no_vm_tool() {
        // `BOOT firmware`: `BOOT direct` needs `virt-copy-out` for the kernel.
        let t = required_tools(
            &parse(&CONTAINER_RECIPE.replace("BOOT direct", "BOOT firmware")).unwrap(),
        );
        assert!(!t.contains(&"virt-copy-out"), "{t:?}");
        // The same copy out of a VM stage still needs it.
        let vm =
            parse("FROM ubuntu:24.04 AS b\nRUN true\nFROM ubuntu:24.04\nCOPY --from=b /a /b\n")
                .unwrap();
        assert!(required_tools(&vm).contains(&"virt-copy-out"));
    }

    /// `COPY --from=<container stage>` reads what was copied out onto the
    /// host, never a disk.
    #[test]
    fn copy_from_a_container_stage_reads_what_was_copied_out() {
        let vf = parse(CONTAINER_RECIPE).unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("app"), "binary").unwrap();
        let mut built = Built::default();
        built
            .copied_out
            .insert(("build".into(), "/out/app".into()), out.path().join("app"));
        let work = tempfile::tempdir().unwrap();
        let groups = stage_op_groups(
            vf.final_stage(),
            std::path::Path::new("."),
            &built,
            work.path(),
            "s0",
        )
        .unwrap();
        let copy = groups
            .iter()
            .find(|g| g.label == "COPY --from=build /out/app /usr/local/bin/app")
            .expect("the COPY --from line has its group");
        let app = out.path().join("app");
        assert!(
            copy.ops
                .iter()
                .any(|o| matches!(o, CustomizeOp::CopyIn(p, _) if *p == app)),
            "{:?}",
            copy.ops
        );
        // Nothing copied out under that name: the disk lookup answers, and
        // there is no disk either.
        let e = stage_op_groups(
            vf.final_stage(),
            std::path::Path::new("."),
            &Built::default(),
            work.path(),
            "s0",
        )
        .unwrap_err();
        assert!(e.to_string().contains("stage was not built"), "{e}");
    }

    /// What a container stage cannot be, each refused at its own line.
    #[test]
    fn a_container_stage_refuses_what_it_cannot_be() {
        let refused = |text: &str, needle: &str| {
            let e = parse(text).unwrap_err().to_string();
            assert!(e.contains(needle), "{text:?}: {e}");
        };
        // The last stage is the image, and a container is not a disk.
        refused(
            "FROM --container golang:1.23 AS build\nRUN true\n",
            "a container is not a disk",
        );
        // Unreachable without a name.
        refused(
            "FROM --container golang:1.23\nRUN true\nFROM ubuntu:24.04\n",
            "needs AS <name>",
        );
        refused(
            "FROM --container scratch AS b\nFROM ubuntu:24.04\n",
            "starts from an image",
        );
        refused("FROM --container\nFROM ubuntu:24.04\n", "needs an image");
        // A VM's lines have no meaning in a container.
        for line in [
            "INSTALL curl",
            "SIZE 4G",
            "KERNEL linux-image-amd64",
            "HOSTNAME x",
        ] {
            refused(
                &format!("FROM --container golang:1.23 AS b\n{line}\nFROM ubuntu:24.04\n"),
                "has no meaning in a container stage",
            );
        }
        // WORKDIR is a container's.
        refused(
            "FROM ubuntu:24.04\nWORKDIR /src\n",
            "only for a container stage",
        );
        // A VM stage starts from a disk, not from a container.
        refused(
            "FROM --container golang:1.23 AS b\nRUN true\nFROM b\n",
            "is a container stage",
        );
        refused(
            "FROM --container golang:1.23 AS b\nRUN true\nFROM --container golang:1.23 AS c\nCOPY --from=b /x /x\nFROM ubuntu:24.04\n",
            "not supported yet",
        );
        refused(
            "FROM --container golang:1.23 AS b\nFROM --container golang:1.23 AS b\nFROM ubuntu:24.04\n",
            "two stages are named 'b'",
        );
        // The flag's word alone, glued to something else, is not the flag.
        let vf = parse("FROM --containerx AS b\nFROM ubuntu:24.04\n");
        assert!(vf.map_or(true, |v| !v.stages[0].container));
    }

    /// The editor grammars highlight exactly what the parser accepts: the
    /// instructions other than FROM/RUN (which each have a rule of their own,
    /// FROM for the stage, RUN for its embedded shell) appear in each grammar
    /// as ONE alternation, in `INSTRUCTIONS` order — so a word added to the
    /// parser and not to a grammar, or the other way round, fails here.
    #[test]
    fn editor_grammars_know_exactly_the_instructions() {
        // Every instruction must reach the parser's match arm…
        for i in INSTRUCTIONS {
            let probe = format!("FROM debian:trixie\n{i}\n");
            if let Err(e) = parse(&probe) {
                assert!(
                    !e.to_string().contains("unknown instruction"),
                    "{i} is listed but the parser refuses it: {e}"
                );
            }
        }
        let rest: Vec<String> = INSTRUCTIONS
            .iter()
            .filter(|i| !matches!(**i, "FROM" | "RUN"))
            .map(|i| i.to_ascii_lowercase())
            .collect();
        let editors = concat!(env!("CARGO_MANIFEST_DIR"), "/../../editors");
        let tm =
            std::fs::read_to_string(format!("{editors}/vscode/syntaxes/vmfile.tmLanguage.json"))
                .unwrap();
        let tm_alt = format!("(?i:({}))", rest.join("|"));
        assert!(
            tm.contains(&tm_alt),
            "the VS Code grammar must carry {tm_alt}"
        );
        let vim = std::fs::read_to_string(format!("{editors}/vim/syntax/vmfile.vim")).unwrap();
        let vim_alt = format!("\\%({}\\)", rest.join("\\|"));
        assert!(
            vim.contains(&vim_alt),
            "the vim syntax must carry {vim_alt}"
        );
        // …and both editors recognise the file under both spellings.
        let pkg = std::fs::read_to_string(format!("{editors}/vscode/package.json")).unwrap();
        let ftd = std::fs::read_to_string(format!("{editors}/vim/ftdetect/vmfile.vim")).unwrap();
        for name in VMFILE_NAMES {
            assert!(
                pkg.contains(&format!("\"{name}\"")),
                "package.json misses {name}"
            );
            assert!(ftd.contains(name), "ftdetect misses {name}");
        }
    }

    /// A hard link is the same file under two names — what a case-insensitive
    /// filesystem does to `Vmfile`/`VMfile`. That is one recipe, not two.
    #[test]
    fn two_names_for_the_same_file_are_not_ambiguous() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Vmfile"), "FROM x\n").unwrap();
        std::fs::hard_link(d.path().join("Vmfile"), d.path().join("VMfile")).unwrap();
        assert_eq!(
            find_vmfile(d.path()).unwrap(),
            Some(d.path().join("Vmfile"))
        );
    }

    /// Only the TOP-LEVEL keys, and both of them.
    ///
    /// The eight generated templates each declared their systemd unit in a
    /// baked `write_files:` and enabled it in a baked `runcmd:`. Neither ran:
    /// `vm create` generates a per-VM NoCloud seed with lists of its own, and
    /// cloud-init replaces the baked ones rather than appending. Measured
    /// 2026-12-05 — the image built, the guest booted, the unit was absent
    /// from `/etc/systemd/system`, and nothing served.
    #[test]
    fn a_baked_cloud_config_is_warned_about_exactly_the_lists_that_are_lost() {
        assert_eq!(
            super::doomed_lists("#cloud-config\nhostname: x\nruncmd:\n  - true\n"),
            vec!["runcmd"]
        );
        assert_eq!(
            super::doomed_lists("#cloud-config\nwrite_files:\n  - path: /a\nruncmd:\n  - true\n"),
            vec!["write_files", "runcmd"]
        );
        // Scalars DO survive the merge — `hostname` reached the guest in the
        // same measurement — so a file with only scalars must stay quiet.
        assert!(super::doomed_lists("#cloud-config\nhostname: x\nssh_pwauth: false\n").is_empty());
    }

    /// A `runcmd:` INSIDE a written file's content is not a key.
    ///
    /// It is a line of a file being written — a nested cloud-config, a script,
    /// a doc. Flagging it would teach the reader to ignore the warning, which
    /// costs more than the warning buys.
    #[test]
    fn the_warning_reads_top_level_keys_and_not_the_body_of_a_written_file() {
        let nested = "#cloud-config\nhostname: x\nwrite_files:\n  - path: /etc/x\n    content: |\n      runcmd:\n        - true\n";
        assert_eq!(super::doomed_lists(nested), vec!["write_files"]);
    }
}
