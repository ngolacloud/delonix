//! `get`, `describe` and `delete` for the Kinds whose record is part of
//! something else: a `NetworkAccessRule` is a rule on a container, an
//! `HTTPRoute` a part of the proxy's configuration, and a `Node` this machine's
//! own record. They are read the way `stack plan` reads them (#1803).

use delonix_model::{Error, Result};

use super::kinds as k;
use super::output::{self, OutputFormat};
use super::reconcile::Actual;

pub(crate) const KINDS: &[&str] = &[k::HTTP_ROUTE, k::NETWORK_ACCESS_RULE, k::NODE];

fn all(kind: &str) -> Result<Vec<Actual>> {
    match kind {
        k::HTTP_ROUTE => super::httproute::actual(&[]),
        k::NETWORK_ACCESS_RULE => super::network_access_rule::actual(&[]),
        _ => super::node::current().map(|n| vec![n]),
    }
}

fn find(kind: &str, name: &str) -> Result<Actual> {
    let found = all(kind)?.into_iter().find(|a| a.name == name);
    found.ok_or_else(|| Error::NotFound(format!("{}: {name}", kind.to_lowercase())))
}

pub(crate) fn cmd_ls(kind: &str, output: OutputFormat) -> Result<()> {
    let output = super::config::resolve_output(&super::util::state_root(), output);
    let rows = all(kind)?;
    if output == OutputFormat::Json {
        let json =
            |a: &Actual| serde_json::json!({ "name": a.name, "stack": a.owner, "spec": a.fields });
        return output::print_json(&rows.iter().map(json).collect::<Vec<_>>());
    }
    let keys: &[&str] = match kind {
        k::NODE => &["schedulable", "taints", "labels"],
        _ => &["target", "direction", "action", "proto", "port", "from"],
    };
    let heads: Vec<String> = keys.iter().map(|key| key.to_uppercase()).collect();
    let mut head = vec!["NAME"];
    head.extend(heads.iter().map(String::as_str));
    head.push("STACK");
    let mut t = output::Table::new(&head);
    let dash = |v: Option<&String>| v.filter(|v| !v.is_empty()).cloned().unwrap_or("-".into());
    for a in &rows {
        let mut row = vec![a.name.clone()];
        row.extend(keys.iter().map(|key| dash(a.fields.get(*key))));
        row.push(dash(a.owner.as_ref()));
        t.row(row);
    }
    t.print();
    Ok(())
}

pub(crate) fn cmd_describe(kind: &str, names: &[String]) -> Result<()> {
    for name in names {
        let a = find(kind, name)?;
        let mut d = output::Describe::new();
        d.field("Name", &a.name)
            .field_opt("Stack", a.owner.as_deref())
            .section("Spec");
        for (key, value) in a.fields.iter().filter(|(_, v)| !v.is_empty()) {
            d.item(format!("{key}: {value}"));
        }
        d.print();
    }
    Ok(())
}

pub(crate) fn cmd_rm(kind: &str, names: &[String]) -> Result<()> {
    for name in names {
        find(kind, name)?;
        match kind {
            k::HTTP_ROUTE => {
                super::httproute::remove_for_prune(name)?;
                println!("HTTPRoute/{name}: {}", super::po::t("removed"));
            }
            k::NETWORK_ACCESS_RULE => super::network_access_rule::remove_for_replace(name)?,
            _ => super::node::reset()?,
        }
    }
    Ok(())
}
