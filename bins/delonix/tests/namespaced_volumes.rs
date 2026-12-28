//! A volume of a namespace through the real binary (ADR-0155): two namespaces
//! hold one name, a command given one of them never reaches the other, and a
//! node snapshot brings each back into its own directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Node(tempfile::TempDir);

impl Node {
    fn new() -> Self {
        Node(tempfile::tempdir().unwrap())
    }

    fn root(&self) -> PathBuf {
        self.0.path().join("root")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_delonix"))
            .env("NO_COLOR", "1")
            .env("DELONIX_ROOT", self.root())
            .env("DELONIX_NET_RUNTIME_DIR", self.0.path().join("net"))
            .env("DELONIX_STORAGE_POOLS_FILE", self.0.path().join("pools"))
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", said(&out));
        said(&out)
    }

    /// The file `f` in the data of the volume `at`, a path under `volumes/`.
    fn file(&self, at: &str) -> PathBuf {
        self.root().join("volumes").join(at).join("_data/f")
    }

    fn read(&self, at: &str) -> String {
        std::fs::read_to_string(self.file(at)).unwrap_or_default()
    }

    /// One `data` in the root and in two namespaces, each saying whose it is.
    fn with_three() -> Self {
        let n = Node::new();
        n.ok(&["volume", "create", "data"]);
        for ns in ["team-a", "team-b"] {
            n.ok(&["volume", "create", "data", "--namespace", ns]);
        }
        for (at, whose) in ALL {
            std::fs::write(n.file(at), whose).unwrap();
        }
        n
    }
}

const ALL: [(&str, &str); 3] = [
    ("data", "root"),
    (".ns/team-a/data", "a"),
    (".ns/team-b/data", "b"),
];

fn said(out: &Output) -> String {
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    text(&out.stdout) + &text(&out.stderr)
}

fn format_of(archive: &Path) -> i64 {
    let out = Command::new("tar")
        .args(["-xzOf", archive.to_str().unwrap(), "manifest.json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["format"].as_i64().unwrap()
}

#[test]
fn a_command_given_a_namespace_reaches_only_its_volume() {
    let n = Node::with_three();
    n.ok(&["volume", "rm", "data", "-n", "team-a"]);
    assert!(!n.file(".ns/team-a/data").exists());
    assert_eq!(n.read(".ns/team-b/data"), "b");
    assert_eq!(n.read("data"), "root");
    let bad = n.run(&["volume", "create", "data", "-n", ".."]);
    assert!(!bad.status.success(), "{}", said(&bad));
}

#[test]
fn a_volumes_snapshot_is_of_its_namespace() {
    let n = Node::with_three();
    n.ok(&[
        "volume", "snapshot", "create", "data", "--name", "s1", "-n", "team-a",
    ]);
    std::fs::write(n.file(".ns/team-a/data"), "changed").unwrap();
    let other = n.run(&["volume", "snapshot", "restore", "data", "s1"]);
    assert!(!other.status.success(), "{}", said(&other));
    let ls = |ns: &str| n.ok(&["volume", "snapshot", "-n", ns, "ls"]);
    assert!(ls("team-a").contains("s1"));
    assert!(!ls("team-b").contains("s1"));
    n.ok(&[
        "volume", "snapshot", "restore", "data", "s1", "-n", "team-a",
    ]);
    for (at, whose) in ALL {
        assert_eq!(n.read(at), whose, "{at}");
    }
    n.ok(&["volume", "snapshot", "rm", "data", "s1", "-n", "team-a"]);
    assert!(!ls("team-a").contains("s1"));
}

#[test]
fn a_node_snapshot_brings_each_volume_back_to_its_namespace() {
    let n = Node::with_three();
    let archive = n.0.path().join("node.tar.gz");
    let at = archive.to_str().unwrap();
    n.ok(&["system", "snapshot", "create", "-o", at, "--volumes"]);
    assert_eq!(format_of(&archive), 2);

    // Back onto the node it was taken from, after the data was lost.
    for (at, _) in ALL {
        std::fs::remove_file(n.file(at)).unwrap();
    }
    n.ok(&["system", "snapshot", "restore", at, "--force"]);
    // And onto a node that never had any of it.
    let fresh = Node::new();
    std::fs::create_dir_all(fresh.root()).unwrap();
    fresh.ok(&["system", "snapshot", "restore", at, "--force"]);
    for (at, whose) in ALL {
        assert_eq!(n.read(at), whose, "{at}");
        assert_eq!(fresh.read(at), whose, "{at} on the fresh node");
    }
}

#[test]
fn an_archive_without_a_namespaces_data_keeps_the_format_an_older_engine_reads() {
    let n = Node::new();
    n.ok(&["volume", "create", "data"]);
    let archive = n.0.path().join("node.tar.gz");
    let at = archive.to_str().unwrap();
    n.ok(&["system", "snapshot", "create", "-o", at, "--volumes"]);
    assert_eq!(format_of(&archive), 1);
}

#[test]
fn one_name_in_two_namespaces_of_a_pool_is_two_volumes_and_both_are_counted() {
    let n = Node::new();
    let pool = n.0.path().join("pool");
    std::fs::create_dir(&pool).unwrap();
    let allow = format!(
        "pools:\n  media:\n    driver: dir\n    path: {}\n    overcommit: {{ maxRatio: 1.0 }}\n",
        pool.display()
    );
    let allowlist = n.0.path().join("pools");
    std::fs::write(&allowlist, allow).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    std::fs::set_permissions(&allowlist, mode).unwrap();
    let doc = n.0.path().join("pool.yaml");
    let head = "apiVersion: storage.delonix.io/v1alpha1\nkind: StoragePool\n";
    std::fs::write(
        &doc,
        format!("{head}metadata: {{ name: media }}\nspec: {{}}\n"),
    )
    .unwrap();
    n.ok(&["stack", "apply", "-f", doc.to_str().unwrap()]);

    let create = |ns: &str, size: &str| {
        n.run(&[
            "volume", "create", "data", "-n", ns, "--pool", "media", "--size", size,
        ])
    };
    for ns in ["team-a", "team-b"] {
        let out = create(ns, "1m");
        assert!(out.status.success(), "{}", said(&out));
    }
    let objects = || std::fs::read_dir(&pool).unwrap().count();
    assert_eq!(objects(), 2);

    // Two of 60% are more than the pool: the other namespace's has to count.
    let rows = n.ok(&["get", "storagepools", "-o", "json"]);
    let rows: serde_json::Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(rows[0]["volumes"], 2, "{rows}");
    let most = rows[0]["capacity_bytes"].as_u64().unwrap() / 10 * 6;
    let first = create("team-c", &most.to_string());
    assert!(first.status.success(), "{}", said(&first));
    let second = create("team-d", &most.to_string());
    assert!(said(&second).contains("DX-5202"), "{}", said(&second));
    assert_eq!(objects(), 3);

    n.ok(&["volume", "rm", "data", "-n", "team-a"]);
    assert_eq!(objects(), 2);
    n.ok(&["volume", "describe", "data", "-n", "team-b"]);
}
