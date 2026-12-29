use super::*;

/// A state root of its own, with a copy of the fixtures a test may damage.
struct Node {
    root: tempfile::TempDir,
    files: tempfile::TempDir,
}

impl Node {
    /// A node that trusts index `a`.
    fn new() -> Node {
        let node = Node {
            root: tempfile::tempdir().unwrap(),
            files: tempfile::tempdir().unwrap(),
        };
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cmd/plugin/fixtures");
        for entry in std::fs::read_dir(fixtures).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), node.files.path().join(entry.file_name())).unwrap();
        }
        node.trust("a").unwrap();
        node
    }

    fn file(&self, name: &str) -> String {
        self.files.path().join(name).display().to_string()
    }

    fn trust(&self, index: &str) -> Result<()> {
        super::index(
            self.root.path(),
            IndexCmd::Add {
                name: index.into(),
                location: self.file(&format!("index-{index}.json")),
                key: self.file(&format!("{index}.pub")).into(),
            },
        )
    }

    fn install(&self, plugin: &str) -> Result<()> {
        install(self.root.path(), plugin, None, None, false, None)
    }

    /// The error of an install, and the proof that it left nothing behind.
    fn install_refused(&self, plugin: &str) -> String {
        let before = installed_names(self.root.path());
        let e = self.install(plugin).expect_err(plugin).to_string();
        assert_eq!(installed_names(self.root.path()), before, "{e}");
        e
    }

    fn version(&self) -> Option<String> {
        rows(self.root.path())
            .unwrap()
            .pop()
            .and_then(|r| r.version)
    }

    fn edit(&self, path: &Path, from: &str, to: &str) {
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains(from), "{from} is not in {}", path.display());
        std::fs::write(path, text.replace(from, to)).unwrap();
    }

    fn record(&self) -> PathBuf {
        plugins_dir(self.root.path()).join("acme.json")
    }

    fn check_document(&self, spec: &str) -> Result<()> {
        check_document(self.root.path(), &widget("acme.example/v1", spec))
    }
}

fn widget(api_version: &str, spec: &str) -> ManifestDoc {
    serde_yaml::from_str(&format!(
        "apiVersion: {api_version}\nkind: Widget\nmetadata: {{ name: w }}\nspec: {spec}\n"
    ))
    .unwrap()
}

fn says(e: &str, what: &str) {
    assert!(e.contains(what), "expected «{what}» in: {e}");
}

#[test]
fn a_kind_is_known_only_while_its_plugin_is_installed() {
    let node = Node::new();
    let e = node.check_document("{ size: small }").unwrap_err();
    says(
        &e.to_string(),
        "no installed plugin provides `acme.example`",
    );

    node.install("acme").unwrap();
    assert_eq!(node.version().as_deref(), Some("1.1.0"));
    node.check_document("{ size: small }").unwrap();
    assert_eq!(find_kind(node.root.path(), "widgets").unwrap().len(), 1);

    std::fs::remove_file(node.record()).unwrap();
    assert!(node.check_document("{ size: small }").is_err());
    assert!(find_kind(node.root.path(), "widgets").unwrap().is_empty());
}

#[test]
fn a_misspelt_field_is_refused_and_a_wrong_version_says_what_there_is() {
    let node = Node::new();
    node.install("acme").unwrap();
    let e = node
        .check_document("{ size: small, door: { opne: true } }")
        .unwrap_err();
    says(&e.to_string(), "spec.door.opne: unknown field");
    let e = check_document(node.root.path(), &widget("acme.example/v2", "{}")).unwrap_err();
    says(&e.to_string(), "acme.example/v1 Widget (acme 1.1.0)");
}

#[test]
fn a_document_that_is_not_the_signed_one_is_refused() {
    let node = Node::new();
    // The bytes changed: the digest catches it.
    let document = node.file("acme-1.1.0.json");
    node.edit(Path::new(&document), "How big it is.", "How big it was.");
    says(&node.install_refused("acme"), "does not match its digest");

    // The index was changed to agree with them: the signature catches it.
    let bytes = std::fs::read(&document).unwrap();
    let index = node.file("index-a.json");
    let listed = PluginIndex::parse(&std::fs::read(&index).unwrap()).unwrap();
    let old = listed.pick("acme", None).unwrap().digest.clone();
    let new = format!("sha256:{}", delonix_oci::sha256_hex(&bytes));
    node.edit(Path::new(&index), &old, &new);
    says(&node.install_refused("acme"), "signature does not verify");
}

#[test]
fn an_index_cannot_relabel_a_document_it_did_not_sign() {
    let node = Node::new();
    let index = node.file("index-a.json");
    // The signed 1.1.0, offered as 9.0.0.
    node.edit(
        Path::new(&index),
        "\"version\": \"1.1.0\"",
        "\"version\": \"9.0.0\"",
    );
    says(
        &node.install_refused("acme"),
        "the document is version 1.1.0",
    );
    // The signed `acme`, offered as another plugin.
    node.edit(
        Path::new(&index),
        "\"name\": \"acme\"",
        "\"name\": \"other\"",
    );
    says(&node.install_refused("other"), "is of the plugin 'acme'");
}

#[test]
fn an_incompatible_plugin_and_one_that_takes_a_name_are_refused() {
    let node = Node::new();
    says(
        &node.install_refused("future"),
        "needs an engine >= 9999.0.0",
    );
    says(
        &node.install_refused("greedy"),
        "belongs to a Kind of this engine",
    );
    node.install("acme").unwrap();
    says(
        &node.install_refused("twin"),
        "already used by the plugin 'acme'",
    );
    // In a named index, because a name nobody here has goes on to the official
    // one, which is on the network.
    let e = install(node.root.path(), "nothing", Some("a"), None, false, None).unwrap_err();
    says(&e.to_string(), "plugin 'nothing' in the index");
    says(&node.install_refused("acme@3.0.0"), "version '3.0.0'");
}

#[test]
fn every_name_the_engine_answers_to_is_taken() {
    for token in [
        "Pod",
        "pods",
        "po",
        "VirtualMachine",
        "vm",
        "Storage",
        "egress",
        "codes",
    ] {
        assert!(engine_owns(token), "{token}");
    }
    assert!(!engine_owns("Widget"));
}

#[test]
fn an_installed_record_is_checked_again_on_every_load() {
    // One damage at a time: the document, then the digest made to agree with it.
    let node = Node::new();
    node.install("acme").unwrap();
    node.edit(&node.record(), "How big it is.", "How big it was.");
    let refused = |what: &str| {
        let row = rows(node.root.path()).unwrap().pop().unwrap();
        says(row.refused.as_deref().unwrap_or_default(), what);
        assert!(provided(node.root.path()).unwrap().is_empty());
        assert!(node.check_document("{ size: small }").is_err());
    };
    refused("does not match its digest");

    let mut record = read_record(&node.record(), "acme").unwrap();
    record.digest = format!(
        "sha256:{}",
        delonix_oci::sha256_hex(record.document.as_bytes())
    );
    save(&node.record(), &record).unwrap();
    refused("signature does not verify");

    std::fs::write(node.record(), "{").unwrap();
    refused("record is unreadable");
    // It is not replaced in silence, and it can be removed.
    says(&node.install_refused("acme"), "remove it first");
    std::fs::remove_file(node.record()).unwrap();
    node.install("acme").unwrap();
}

#[test]
fn going_back_or_changing_publisher_is_never_silent() {
    let node = Node::new();
    node.install("acme@1.0.0").unwrap();
    node.install("acme").unwrap();
    assert_eq!(node.version().as_deref(), Some("1.1.0"));
    // The same one again is not a change.
    node.install("acme").unwrap();
    node.install("acme@1.0.0").unwrap();
    assert_eq!(node.version().as_deref(), Some("1.0.0"));

    // An index that lost the newer version does not take the node back.
    node.install("acme").unwrap();
    let index = node.file("index-a.json");
    let mut listed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    listed["plugins"][0]["versions"]
        .as_array_mut()
        .unwrap()
        .pop();
    std::fs::write(&index, listed.to_string()).unwrap();
    says(
        &node.install_refused("acme"),
        "a newer version is installed",
    );

    // Two indexes with the same name: neither is chosen for the operator.
    node.trust("b").unwrap();
    says(&node.install_refused("acme"), "more than one index");
    let e = install(node.root.path(), "acme", Some("b"), None, false, None).unwrap_err();
    says(&e.to_string(), "signed with another key");
    assert_eq!(node.version().as_deref(), Some("1.1.0"));
}

#[test]
fn a_local_document_says_who_signed_it_or_that_nobody_did() {
    let node = Node::new();
    let path = node.file("acme-1.0.0.json");
    let root = node.root.path();
    says(&node.install_refused(&path), "--allow-unsigned");

    let listed = PluginIndex::parse(&std::fs::read(node.file("index-a.json")).unwrap()).unwrap();
    let signature = &listed.pick("acme", Some("1.0.0")).unwrap().signature;
    std::fs::write(format!("{path}.sig"), signature).unwrap();
    let (a, b) = (
        PathBuf::from(node.file("a.pub")),
        PathBuf::from(node.file("b.pub")),
    );
    let e = install(root, &path, None, Some(&b), false, None).unwrap_err();
    says(&e.to_string(), "signature does not verify");
    install(root, &path, None, Some(&a), false, None).unwrap();
    assert!(rows(root).unwrap()[0].signed_by.is_some());

    // Signed to unsigned is a change of publisher.
    let e = install(root, &path, None, None, true, None).unwrap_err();
    says(&e.to_string(), "signed with another key");
    std::fs::remove_file(node.record()).unwrap();
    install(root, &path, None, None, true, None).unwrap();
    assert!(rows(root).unwrap()[0].signed_by.is_none());
    // And a name never takes the flag that skips the signature.
    assert!(install(root, "acme", None, None, true, None).is_err());
}

#[test]
fn an_index_needs_a_real_key_and_an_address_that_cannot_be_read_in_transit() {
    let node = Node::new();
    let add = |location: &str, key: &str| {
        let action = IndexCmd::Add {
            name: "x".into(),
            location: location.into(),
            key: node.file(key).into(),
        };
        super::index(node.root.path(), action)
            .unwrap_err()
            .to_string()
    };
    add(&node.file("index-a.json"), "index-a.json");
    says(
        &add("http://plugins.example/index.json", "a.pub"),
        "https://",
    );
    says(&add("https://plugins.example/i.json?x=1", "a.pub"), "`?`");
    says(&add(&node.file("acme-1.0.0.json"), "a.pub"), "not usable");
    says(&node.trust("a").unwrap_err().to_string(), "exists");
    assert!(record_path(node.root.path(), "../x").is_err());
}

/// Every command that acts loads through `load`/`load_str`, so this is the
/// refusal of all of them; the engine's own documents are not affected.
#[test]
fn a_file_with_a_plugin_kind_is_refused_whole_by_the_commands_that_act() {
    let doc = widget("acme.example/v1", "{ size: small }");
    let own: ManifestDoc = serde_yaml::from_str(
        "apiVersion: networking.delonix.io/v1beta1\nkind: Network\nmetadata: { name: n }\nspec: {}\n",
    )
    .unwrap();
    refuse(std::slice::from_ref(&own), "t").unwrap();
    says(
        &refuse(&[own, doc], "t").unwrap_err().to_string(),
        "nothing was done",
    );
}

#[test]
fn each_version_of_a_kind_is_checked_with_its_own_schema() {
    let node = Node::new();
    let path = node.file("two-1.0.0.json");
    let text = std::fs::read_to_string(node.file("acme-1.0.0.json")).unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut v2 = doc["kinds"][0].clone();
    v2["apiVersion"] = "acme.example/v2".into();
    v2["schema"] =
        serde_json::json!({ "type": "object", "properties": { "litres": { "type": "integer" } } });
    doc["kinds"].as_array_mut().unwrap().insert(0, v2);
    std::fs::write(&path, doc.to_string()).unwrap();
    let root = node.root.path();
    install(root, &path, None, None, true, None).unwrap();

    let check = |version: &str, spec: &str| {
        check_document(root, &widget(&format!("acme.example/{version}"), spec))
    };
    check("v1", "{ size: small }").unwrap();
    check("v2", "{ litres: 3 }").unwrap();
    says(
        &check("v2", "{ size: small }").unwrap_err().to_string(),
        "spec.size: unknown field",
    );
    says(
        &check("v3", "{}").unwrap_err().to_string(),
        "acme.example/v2 Widget",
    );
    let versions: Vec<String> = find_kind(root, "widget")
        .unwrap()
        .into_iter()
        .map(|p| p.kind.api_version)
        .collect();
    assert_eq!(versions, ["acme.example/v2", "acme.example/v1"]);
}
