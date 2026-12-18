//! `AppService` (ADR-0127 D7): the applications this node registered.
//!
//! The record is the one `delonix app new` writes, read and forgotten through
//! `delonix_model::app_record` — the path, the encoding and the damaged-record
//! message live there, so the CLI and this API cannot say two different things
//! about the same file.

use std::path::Path;

use delonix_model::app_record::{self, AppRecord};
use tonic::Status;

use crate::operations::{self, Begun};
use crate::page;
use crate::proto::v1::{
    App, AppSpec, DeleteAppRequest, GetAppRequest, ListAppsRequest, ListAppsResponse, Operation,
    PageResponse, ResourceMeta,
};

const COLLECTION: &str = "/v1/apps";

fn status(e: delonix_model::Error) -> Status {
    crate::network_ops::status_of(&e)
}

/// Every record under `root`, by name.
fn all(root: &Path) -> Result<Vec<AppRecord>, Status> {
    let dir = app_record::records_dir(root);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Status::internal(format!("{}: {e}", dir.display()))),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|x| x == "json") {
            if let Some(r) = app_record::decode_read(std::fs::read(&path), &path).map_err(status)? {
                out.push(r);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn message(r: &AppRecord) -> App {
    App {
        meta: Some(ResourceMeta {
            name: r.name.clone(),
            create_time: Some(pbjson_types::Timestamp {
                seconds: r.created_unix as i64,
                nanos: 0,
            }),
            ..Default::default()
        }),
        spec: Some(AppSpec {
            directory: r.dir.display().to_string(),
            template: r.template.clone().unwrap_or_default(),
            directory_exists: r.dir.is_dir(),
        }),
        links: vec![
            crate::node::link("self", &format!("{COLLECTION}/{}", page::escape(&r.name))),
            crate::node::link("collection", COLLECTION),
        ],
    }
}

fn find(root: &Path, name: &str) -> Result<AppRecord, Status> {
    if !app_record::valid_name(name) {
        return Err(Status::invalid_argument(format!(
            "'{name}' is not an application name (lowercase letters, digits and inner hyphens)"
        )));
    }
    let path = app_record::record_path(root, name);
    app_record::decode_read(std::fs::read(&path), &path)
        .map_err(status)?
        .ok_or_else(|| Status::not_found(format!("application '{name}'")))
}

/// `ListApps` under `root`, ordered by name, one page at a time.
pub fn list_in(root: &Path, req: &ListAppsRequest) -> Result<ListAppsResponse, Status> {
    let page_req = req.page.clone().unwrap_or_default();
    let size = page::size(&page_req)?;
    let after = page::after(&page_req)?;
    let all = all(root)?;
    let mut matching = all
        .iter()
        .filter(|r| after.as_ref().is_none_or(|a| r.name > *a));
    let shown: Vec<&AppRecord> = matching.by_ref().take(size).collect();
    let next = match (matching.next(), shown.last()) {
        (Some(_), Some(last)) => page::encode_token(&last.name),
        _ => String::new(),
    };
    let href = |token: &str| page::href(COLLECTION, "", &page_req, token);
    let mut links = vec![
        crate::node::link("self", &href(&page_req.page_token)),
        crate::node::link("root", "/v1"),
    ];
    if !next.is_empty() {
        links.push(crate::node::link("next", &href(&next)));
    }
    Ok(ListAppsResponse {
        apps: shown.into_iter().map(message).collect(),
        page: Some(PageResponse {
            next_page_token: next,
        }),
        links,
    })
}

/// `GetApp` under `root`.
pub fn get_in(root: &Path, req: &GetAppRequest) -> Result<App, Status> {
    find(root, &req.name).map(|r| message(&r))
}

/// `DeleteApp` under `root`: forgets the record, never the directory.
/// Idempotent by `request_id`, like every other delete of this API.
pub fn delete_in(root: &Path, req: &DeleteAppRequest) -> Result<Operation, Status> {
    let target = format!("App/{}", req.name);
    // Before "not found", which the first request itself made true.
    if let Some(found) = operations::replay(root, "delete", &target, &req.request_id, "")? {
        return Ok(operations::message(&found));
    }
    find(root, &req.name)?;
    let rec = match operations::begin(root, "delete", &target, &req.request_id, "")? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let path = app_record::record_path(root, &req.name);
    let outcome = std::fs::remove_file(&path)
        .map(|()| COLLECTION.to_string())
        .map_err(|e| delonix_model::Error::Invalid(format!("{}: {e}", path.display())));
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::v1::PageRequest;

    fn root_with(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(app_record::records_dir(dir.path())).unwrap();
        for n in names {
            let rec = AppRecord {
                name: n.to_string(),
                dir: dir.path().join(n),
                template: Some("go".into()),
                created_unix: 1_765_000_000,
            };
            std::fs::write(
                app_record::record_path(dir.path(), n),
                app_record::encode(&rec).unwrap(),
            )
            .unwrap();
        }
        std::fs::create_dir(dir.path().join("loja")).ok();
        dir
    }

    #[test]
    fn the_list_is_by_name_and_pages() {
        let root = root_with(&["site", "loja", "api"]);
        let first = list_in(
            root.path(),
            &ListAppsRequest {
                page: Some(PageRequest {
                    page_size: 2,
                    page_token: String::new(),
                }),
            },
        )
        .unwrap();
        let names: Vec<&str> = first
            .apps
            .iter()
            .map(|a| a.meta.as_ref().unwrap().name.as_str())
            .collect();
        assert_eq!(names, ["api", "loja"]);
        let token = first.page.unwrap().next_page_token;
        assert!(!token.is_empty());
        let rest = list_in(
            root.path(),
            &ListAppsRequest {
                page: Some(PageRequest {
                    page_size: 2,
                    page_token: token,
                }),
            },
        )
        .unwrap();
        assert_eq!(rest.apps.len(), 1);
        assert_eq!(rest.apps[0].meta.as_ref().unwrap().name, "site");
        assert!(rest.page.unwrap().next_page_token.is_empty());
        // No record at all is an empty list, not an error.
        let empty = tempfile::tempdir().unwrap();
        assert!(list_in(empty.path(), &ListAppsRequest::default())
            .unwrap()
            .apps
            .is_empty());
    }

    #[test]
    fn get_says_where_the_project_is_and_whether_it_is_still_there() {
        let root = root_with(&["loja", "gone"]);
        let loja = get_in(
            root.path(),
            &GetAppRequest {
                name: "loja".into(),
            },
        )
        .unwrap();
        let spec = loja.spec.unwrap();
        assert!(spec.directory.ends_with("/loja") && spec.directory_exists);
        assert_eq!(spec.template, "go");
        let gone = get_in(
            root.path(),
            &GetAppRequest {
                name: "gone".into(),
            },
        )
        .unwrap();
        assert!(!gone.spec.unwrap().directory_exists);
        let missing = get_in(
            root.path(),
            &GetAppRequest {
                name: "nope".into(),
            },
        )
        .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);
        let bad = get_in(
            root.path(),
            &GetAppRequest {
                name: "../x".into(),
            },
        )
        .unwrap_err();
        assert_eq!(bad.code(), tonic::Code::InvalidArgument);
    }

    /// Forgets the record and nothing else; the same request_id again is the
    /// same operation, not a NotFound.
    #[test]
    fn delete_forgets_the_record_keeps_the_directory_and_replays() {
        let root = root_with(&["loja"]);
        let req = DeleteAppRequest {
            name: "loja".into(),
            request_id: "r1".into(),
        };
        let op = delete_in(root.path(), &req).unwrap();
        assert_eq!(
            op.state,
            crate::proto::v1::OperationState::Succeeded as i32,
            "{op:?}"
        );
        assert!(!app_record::record_path(root.path(), "loja").exists());
        assert!(root.path().join("loja").is_dir(), "the directory stays");
        let again = delete_in(root.path(), &req).unwrap();
        assert_eq!(again.id, op.id, "the same request_id is the same operation");
        let other = DeleteAppRequest {
            name: "loja".into(),
            request_id: "r2".into(),
        };
        assert_eq!(
            delete_in(root.path(), &other).unwrap_err().code(),
            tonic::Code::NotFound
        );
    }
}
