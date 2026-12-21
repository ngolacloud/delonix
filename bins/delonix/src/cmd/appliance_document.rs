//! `delonix appliance --dry-run -o yaml` (ADR-0144 A4, P6b): the
//! `kind: VirtualMachine` a run is equal to.
//!
//! The document is built from the very `vm create` the run would make
//! ([`super::vm::VmCmd::Create`]), so the two cannot describe different VMs,
//! and [`spec`] takes that struct apart field by field with no `..`: a flag
//! added to `vm create` does not compile here until somebody has said what it
//! is in a manifest.
//!
//! Three things a run does have no place in a document, and each is handled
//! where a person can see it:
//! - a flag the Kind has no field for is REFUSED by name ([`undeclarable`]) —
//!   printing a document without it would be printing another VM;
//! - the login the run hands in (ADR-0146 D1) is a password, and a document
//!   never holds one: the image then makes its own, and the document says so;
//! - how long to wait (`--boot-timeout`, `--ready-timeout`,
//!   `--no-wait-ready`) belongs to the run and not to the VM.

use delonix_compute::credentials::CredentialsSpec;
use delonix_model::{Error, Result};
use serde_yaml::{Mapping, Value};

use super::appliance::ApplianceArgs;

/// The formats `--dry-run -o` takes. Its own enum and not
/// [`super::output::OutputFormat`]: that one is `table|json` for listings
/// (ADR-0005), and this prints a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DocumentFormat {
    Yaml,
}

/// Where the document's disk comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disk<'a> {
    /// `pull:` — the reference, pinned to the digest this run resolved.
    Pull(&'a str),
    /// `disk:` — the registry did not answer, so the only thing known is the
    /// name of the image already in this node's store.
    Store(&'a str),
}

/// The flags of this run that no field of `kind: VirtualMachine` can carry,
/// with the reason. Empty: the document is the equal of the run.
pub(crate) fn undeclarable(args: &ApplianceArgs) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    if args.verify.is_some() {
        out.push((
            "--verify",
            super::po::t(
                "a key file is a path on this machine, and a manifest is applied on others",
            ),
        ));
    }
    if args.admin_password_file.is_some() {
        out.push((
            "--admin-password-file",
            super::po::t("a manifest never holds a password, nor hands one to the guest"),
        ));
    }
    if args.disk_size_gib.is_some() {
        out.push((
            "--disk-size",
            super::po::t("`kind: VirtualMachine` has no disk size: the VM takes the image's own"),
        ));
    }
    if args.rm {
        out.push((
            "--rm",
            super::po::t("a VM declared in a manifest is kept, not destroyed when it stops"),
        ));
    }
    out
}

/// [`undeclarable`] as the refusal a person reads, naming every flag at once.
pub(crate) fn refuse_undeclarable(args: &ApplianceArgs) -> Result<()> {
    let found = undeclarable(args);
    if found.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = found
        .iter()
        .map(|(flag, why)| format!("  {flag}: {why}"))
        .collect();
    Err(Error::Invalid(format!(
        "{}\n{}",
        super::po::t("-o yaml: this run has no equal document, because of"),
        lines.join("\n")
    )))
}

/// The `spec` of the document: only what the run decided, so a field left to
/// the image stays the image's in the document too.
fn spec(
    c: &super::vm::VmCmd,
    disk: Disk,
    credentials: Option<&CredentialsSpec>,
) -> Result<(String, Option<String>, Mapping)> {
    let super::vm::VmCmd::Create {
        name,
        vcpus,
        memory,
        network,
        namespace,
        ssh_keys,
        backend,
        net_mode,
        bridge,
        ip,
        publish,
        // `disk` is the store's name on THIS node: the document takes it from
        // [`Disk`], which knows where the image came from.
        disk: _,
        // The login's seed: a password, never in a document.
        user_data: _,
        // Refused before this by `undeclarable`.
        disk_size_gib: _,
        rm: _,
        // The run's own waiting.
        wait: _,
        boot_timeout: _,
        // `delonix appliance` has no flag for any of these, and its
        // `create_for` leaves them all at `vm create`'s defaults.
        url_img: _,
        distro: _,
        kernel: _,
        initrd: _,
        firmware: _,
        cmdline: _,
        seed: _,
        hostname: _,
        restart_policy: _,
        hugepages: _,
        cpu_affinity: _,
        devices: _,
        require: _,
        allow_mac_spoofing: _,
        allow_source: _,
        vnc: _,
        console: _,
        vcpus_max: _,
        memory_max: _,
        rm_after: _,
        capture_serial: _,
    } = c
    else {
        return Err(Error::Invalid("not a `vm create`".into()));
    };
    let mut m = Mapping::new();
    let mut set = |k: &str, v: Value| {
        m.insert(k.into(), v);
    };
    match disk {
        Disk::Pull(reference) => set("pull", reference.into()),
        Disk::Store(image) => set("disk", image.into()),
    }
    if let Some(v) = vcpus {
        set("vcpus", (*v).into());
    }
    if let Some(v) = memory {
        set("memory", v.as_str().into());
    }
    if let Some(b) = backend {
        // The canonical name: `--backend` takes aliases (`ch`, `kvm`) and
        // `provider.type` does not.
        let ty = delonix_vm::valid_backend_name(b)?;
        let mut p = Mapping::new();
        p.insert("type".into(), ty.into());
        set("provider", Value::Mapping(p));
    }
    // The default is left out and not spelled: `stack validate` looks a NAMED
    // network up among the declared and the stored ones, and `ingress` is
    // neither — measured, it refused every document that said it.
    if *network != super::vm::default_network() {
        set("network", network.as_str().into());
    }
    for (key, value) in [("netMode", net_mode), ("bridge", bridge), ("ip", ip)] {
        if let Some(v) = value {
            set(key, v.as_str().into());
        }
    }
    if !publish.is_empty() {
        set(
            "ports",
            publish.iter().map(|p| Value::from(p.as_str())).collect(),
        );
    }
    if !ssh_keys.is_empty() {
        // The key itself and not the `@file` it was read from: the file is on
        // this machine, and a public key is not a secret.
        let keys = ssh_keys
            .iter()
            .map(|k| super::vm::resolve_ssh_key(k).map(Value::from))
            .collect::<Result<Vec<_>>>()?;
        set("sshKeys", Value::Sequence(keys));
    }
    if let Some(c) = credentials {
        let v = serde_yaml::to_value(c).map_err(|e| Error::Invalid(e.to_string()))?;
        set("credentials", v);
    }
    Ok((name.clone(), namespace.clone(), m))
}

/// The whole document, as text ready for `stack apply -f -`. `notes` are the
/// things it cannot carry, written as comments at its head so that they travel
/// with it when it is saved to a file.
/// `mark` is the `<product>@<digest>` a run records on its VM, which `apply`
/// carries over ([`super::appliance::carry`]).
pub(crate) fn render(
    c: &super::vm::VmCmd,
    mark: &str,
    disk: Disk,
    credentials: Option<&CredentialsSpec>,
    notes: &[String],
) -> Result<String> {
    let (name, namespace, spec) = spec(c, disk, credentials)?;
    let mut metadata = Mapping::new();
    metadata.insert("name".into(), name.into());
    if let Some(ns) = namespace {
        metadata.insert("namespace".into(), ns.into());
    }
    let mut annotations = Mapping::new();
    annotations.insert(super::appliance::ANNOTATION.into(), mark.into());
    metadata.insert("annotations".into(), Value::Mapping(annotations));
    let mut doc = Mapping::new();
    doc.insert("apiVersion".into(), "compute.delonix.io/v1beta1".into());
    doc.insert("kind".into(), "VirtualMachine".into());
    doc.insert("metadata".into(), Value::Mapping(metadata));
    doc.insert("spec".into(), Value::Mapping(spec));
    let body = serde_yaml::to_string(&doc).map_err(|e| Error::Invalid(e.to_string()))?;
    let head: String = notes
        .iter()
        .flat_map(|n| n.lines())
        .map(|l| format!("# {l}\n"))
        .collect();
    Ok(format!("{head}{body}"))
}

#[cfg(test)]
mod tests {
    use super::super::appliance::{create_for, ApplianceArgs, Publish};
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: ApplianceArgs,
    }

    fn args(flags: &[&str]) -> ApplianceArgs {
        let mut argv = vec!["appliance", "--image", "glpi"];
        argv.extend(flags);
        Cli::try_parse_from(argv).unwrap().args
    }

    const MARK: &str = "glpi@sha256:1111";
    const PINNED: &str = "ghcr.io/ngolacloud/delonix-vm-appliances@sha256:1111111111111111111111111111111111111111111111111111111111111111";

    fn document(flags: &[&str], backend: Option<&str>, disk: Disk) -> String {
        let a = args(flags);
        let plan = Publish {
            specs: vec!["127.0.0.1:8080:80".into()],
            left: Vec::new(),
            url_port: Some(8080),
        };
        let c = create_for(
            &a,
            "itsm",
            "the-store-name",
            &a.memory,
            &backend.map(str::to_string),
            &plan,
            Some("/tmp/a-seed-with-a-password".into()),
        );
        render(&c, MARK, disk, None, &[]).unwrap()
    }

    /// The spec as the manifest's own reader understands it, so a field written
    /// under a name `kind: VirtualMachine` does not have reads back as null
    /// here instead of passing for being in the text.
    fn read_back(text: &str) -> (super::super::manifest::ManifestDoc, Value) {
        let mut docs = super::super::manifest::load_str(text, "-").unwrap();
        assert_eq!(docs.len(), 1);
        let doc = docs.remove(0);
        for key in doc.spec.as_mapping().unwrap().keys() {
            let key = key.as_str().unwrap();
            assert!(
                super::super::vm::VM_SPEC_FIELDS.contains(&key),
                "`{key}` is not a field of kind: VirtualMachine"
            );
        }
        let spec = super::super::vm::vm_spec_of(&doc).unwrap();
        (doc, serde_yaml::to_value(spec).unwrap())
    }

    #[test]
    fn the_document_reads_back_as_the_vm_the_run_would_create() {
        let text = document(
            &[
                "--vcpus",
                "3",
                "--memory",
                "6G",
                "--namespace",
                "ops",
                "--network",
                "lab",
                "--net-mode",
                "nat",
                "--bridge",
                "br7",
                "--ip",
                "192.168.122.9",
                "--ssh-key",
                "ssh-ed25519 AAAA one",
            ],
            Some("kvm"),
            Disk::Pull(PINNED),
        );
        let (doc, spec) = read_back(&text);
        assert_eq!(doc.kind, "VirtualMachine");
        assert_eq!(doc.metadata.name, "itsm");
        assert_eq!(doc.metadata.namespace.as_deref(), Some("ops"));
        assert_eq!(spec["pull"], PINNED);
        assert_eq!(spec["disk"], "");
        assert_eq!(spec["vcpus"], 3);
        assert_eq!(spec["memory"], "6G");
        // The alias `kvm`, by the name `provider.type` takes.
        assert_eq!(spec["backend"], "libvirt");
        assert_eq!(spec["network"], "lab");
        assert_eq!(spec["netMode"], "nat");
        assert_eq!(spec["bridge"], "br7");
        assert_eq!(spec["ip"], "192.168.122.9");
        assert_eq!(spec["ports"][0], "127.0.0.1:8080:80");
        assert_eq!(spec["sshKeys"][0], "ssh-ed25519 AAAA one");
        assert_eq!(
            super::super::vm::legacy_provider_spellings(&doc.spec),
            Vec::<String>::new()
        );
    }

    /// The mark goes from the document to the record, and a document without
    /// one does not take the record's away.
    #[test]
    fn the_vm_of_the_document_is_marked_as_the_appliance_the_run_would_make() {
        let (doc, _) = read_back(&document(&[], None, Disk::Pull(PINNED)));
        let mut record = std::collections::BTreeMap::new();
        super::super::appliance::carry(&doc.metadata.annotations, &mut record);
        assert_eq!(record.get("delonix.io/appliance").unwrap(), MARK);
        super::super::appliance::carry(&Default::default(), &mut record);
        assert_eq!(record.get("delonix.io/appliance").unwrap(), MARK);
    }

    /// What the run left to the image is left to the image: a `vcpus: 1`
    /// written here would override the image's own on every apply.
    #[test]
    fn what_the_run_did_not_decide_is_not_written() {
        let text = document(&[], None, Disk::Pull(PINNED));
        let (doc, spec) = read_back(&text);
        let keys: Vec<&str> = doc
            .spec
            .as_mapping()
            .unwrap()
            .keys()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(keys, ["pull", "ports"]);
        // Nor is it lost: the reader fills in the network the run would use.
        assert_eq!(spec["network"], args(&[]).network.as_str());
    }

    #[test]
    fn the_seed_and_the_store_name_of_this_node_never_reach_the_document() {
        let text = document(&[], None, Disk::Pull(PINNED));
        assert!(!text.contains("a-seed-with-a-password"), "{text}");
        assert!(!text.contains("the-store-name"), "{text}");
        let offline = document(&[], None, Disk::Store("glpi-111111111111"));
        let (_, spec) = read_back(&offline);
        assert_eq!(spec["disk"], "glpi-111111111111");
        assert_eq!(spec["pull"], Value::Null);
    }

    #[test]
    fn an_ssh_key_file_is_written_as_the_key_and_not_as_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id.pub");
        std::fs::write(&path, "ssh-ed25519 BBBB two\n").unwrap();
        let flag = format!("@{}", path.display());
        let (_, spec) = read_back(&document(&["--ssh-key", &flag], None, Disk::Pull(PINNED)));
        assert_eq!(spec["sshKeys"][0], "ssh-ed25519 BBBB two");
    }

    #[test]
    fn a_generated_login_is_declared_as_a_pointer_and_notes_are_comments() {
        let a = args(&[]);
        let plan = Publish {
            specs: Vec::new(),
            left: Vec::new(),
            url_port: None,
        };
        let c = create_for(&a, "siem", "x", &None, &None, &plan, None);
        let login = super::super::appliance_login::pointer(Some(
            "user=admin;password=generated:/root/wazuh-passwords.txt",
        ));
        let text = render(
            &c,
            MARK,
            Disk::Pull(PINNED),
            login.as_ref(),
            &["first line\nsecond: line".into()],
        )
        .unwrap();
        assert!(
            text.starts_with("# first line\n# second: line\napiVersion: "),
            "{text}"
        );
        let (_, spec) = read_back(&text);
        assert_eq!(spec["credentials"]["user"], "admin");
        assert_eq!(
            spec["credentials"]["note"],
            "on the VM: /root/wazuh-passwords.txt"
        );
        assert_eq!(spec["credentials"]["password"], Value::Null);
    }

    /// One case per flag, each alone: a list checked as a whole passes with
    /// three of the four missing.
    #[test]
    fn a_flag_with_no_declarative_form_is_refused_by_its_name() {
        for (flags, name) in [
            (&["--verify", "/k.pub"][..], "--verify"),
            (
                &["--admin-password-file", "/p"][..],
                "--admin-password-file",
            ),
            (&["--disk-size", "40"][..], "--disk-size"),
            (&["--rm"][..], "--rm"),
        ] {
            let a = args(flags);
            let found: Vec<&str> = undeclarable(&a).iter().map(|(f, _)| *f).collect();
            assert_eq!(found, [name]);
            let e = refuse_undeclarable(&a).unwrap_err().to_string();
            assert!(e.contains(&format!("\n  {name}: ")), "{e}");
        }
        // The waits belong to the run: they change no VM and refuse nothing.
        let waits = args(&[
            "--boot-timeout",
            "5",
            "--ready-timeout",
            "9",
            "--no-wait-ready",
        ]);
        assert!(refuse_undeclarable(&waits).is_ok());
    }

    #[test]
    fn the_format_is_only_taken_with_dry_run() {
        let parse = |flags: &[&str]| {
            let mut argv = vec!["appliance", "--image", "glpi"];
            argv.extend(flags);
            Cli::try_parse_from(argv).map(|c| c.args.output)
        };
        assert!(parse(&["-o", "yaml"]).is_err());
        assert_eq!(
            parse(&["--dry-run", "-o", "yaml"]).unwrap(),
            Some(DocumentFormat::Yaml)
        );
        assert_eq!(parse(&["--dry-run"]).unwrap(), None);
    }
}
