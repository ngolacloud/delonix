//! `delonix init` — looks at the directory and starts the RIGHT project for it.
//!
//! `stack init` already generates a complete, filled-in project, and `vm init` does the
//! same for a VM. What was missing is the step before those: knowing which one to call, and
//! with which template. That is the whole job here — detect, **say what was detected and
//! why**, and dispatch. It generates nothing of its own.
//!
//! The detection reads the project's own manifests — the dependencies declared in
//! `package.json`, `composer.json`, `pyproject.toml` or `requirements.txt` — because a file
//! NAME does not say which framework a project uses: a `composer.json` is any PHP project,
//! a `package.json` any Node one. When the manifest names no framework a template exists
//! for, the answer is "unknown" and the generic scaffold, with the reason printed, never a
//! template picked because it was the last rule left. [`detect`] is pure over the file
//! names and contents it is given, so every case is testable without a disk.
//!
//! Precedence: an explicit `-t` wins over everything detected, a compose file and a
//! VMfile included (with a warning naming the file); without `-t`, a VMfile goes to
//! `vm init`, and a compose file — under any of the FOUR names the Compose
//! Specification gives — is already served by `delonix compose up`.
//!
//! `--up` is forwarded to whichever generator is dispatched to, the same flag
//! `stack init` and `vm init` carry. It was missing here while 23 generated files
//! (README and compose.yaml headers of every template) taught `delonix init --up`,
//! which answered `unexpected argument '--up' found`.

use std::path::Path;

use delonix_model::Result;

/// Every file name the Compose Specification accepts, most-preferred first. A project
/// carrying any of them is already served by `delonix compose up`.
const COMPOSE_NAMES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// What the directory looks like, and the evidence for saying so.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Detection {
    /// `stack init --template <t>`; `None` = the generic scaffold.
    pub(crate) template: Option<&'static str>,
    /// A VM project (`VMfile` present) — `vm init`, not `stack init`.
    pub(crate) vm: bool,
    /// The file (and dependency) that decided it. Printed, so the guess is auditable.
    pub(crate) evidence: &'static str,
    /// Set when the right answer is NOT to generate anything.
    pub(crate) already_served: Option<&'static str>,
    /// A manifest was found but names no framework a template exists for.
    pub(crate) unknown: bool,
}

impl Detection {
    fn tpl(template: &'static str, evidence: &'static str) -> Self {
        Self {
            template: Some(template),
            vm: false,
            evidence,
            already_served: None,
            unknown: false,
        }
    }

    fn generic(evidence: &'static str) -> Self {
        Self {
            template: None,
            vm: false,
            evidence,
            already_served: None,
            unknown: false,
        }
    }

    fn unknown(evidence: &'static str) -> Self {
        Self {
            unknown: true,
            ..Self::generic(evidence)
        }
    }
}

/// The manifest contents [`detect`] reads (each `None` when the file is absent).
#[derive(Debug, Default)]
pub(crate) struct Manifests {
    pub(crate) package_json: Option<String>,
    pub(crate) composer_json: Option<String>,
    pub(crate) pyproject: Option<String>,
    pub(crate) requirements: Option<String>,
}

impl Manifests {
    fn read(dir: &Path) -> Self {
        let r = |f: &str| std::fs::read_to_string(dir.join(f)).ok();
        Self {
            package_json: r("package.json"),
            composer_json: r("composer.json"),
            pyproject: r("pyproject.toml"),
            requirements: r("requirements.txt"),
        }
    }
}

/// The dependency names a `package.json` or `composer.json` declares, in any of the
/// dependency maps. `None` when the text is not a JSON object.
fn json_dependencies(text: &str, maps: &[&str]) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = v.as_object()?;
    Some(
        maps.iter()
            .filter_map(|m| obj.get(*m).and_then(|d| d.as_object()))
            .flat_map(|d| d.keys().cloned())
            .collect(),
    )
}

/// The distribution name at the start of a PEP 508 requirement (`Django>=5 ; x` →
/// `django`), normalised the way pip compares names.
fn requirement_name(req: &str) -> Option<String> {
    let name: String = req
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    (!name.is_empty()).then(|| name.to_ascii_lowercase().replace(['_', '.'], "-"))
}

/// Requirement names in a `requirements.txt` (comments, options and blank lines skipped).
fn requirements_txt_names(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty() && !l.starts_with('-'))
        .filter_map(requirement_name)
        .collect()
}

/// Requirement names a `pyproject.toml` declares: the string items of
/// `[project] dependencies`, `[project.optional-dependencies]` and `[dependency-groups]`
/// arrays, and the keys of Poetry's dependency tables. A line-level reader, not a TOML
/// parser: it looks only where requirements are declared, so a `description = "a FastAPI
/// service"` never counts as a dependency.
fn pyproject_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut table = String::new();
    let mut in_array = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') && !in_array {
            table = line
                .trim_matches(|c| c == '[' || c == ']')
                .trim()
                .to_string();
            continue;
        }
        let poetry = table.starts_with("tool.poetry") && table.ends_with("dependencies");
        if !in_array {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().trim_matches('"');
            if poetry {
                if let Some(n) = requirement_name(key) {
                    if n != "python" {
                        names.push(n);
                    }
                }
                continue;
            }
            let arrays = key == "dependencies"
                || table == "project.optional-dependencies"
                || table == "dependency-groups";
            if arrays && value.trim_start().starts_with('[') {
                in_array = true;
                scan_quoted(value, &mut names);
                if value.contains(']') {
                    in_array = false;
                }
            }
            continue;
        }
        scan_quoted(line, &mut names);
        if line.contains(']') {
            in_array = false;
        }
    }
    names
}

/// Pushes the requirement name of every quoted string on `line`.
fn scan_quoted(line: &str, names: &mut Vec<String>) {
    for (i, part) in line.split(['"', '\'']).enumerate() {
        if i % 2 == 1 {
            if let Some(n) = requirement_name(part) {
                names.push(n);
            }
        }
    }
}

/// Decides from the file names present and the manifests' declared dependencies. Ordered
/// most-specific first: a Django project also has `.py` files, and a Next.js one also has
/// `package.json` — the broader rule must not win just because it was checked earlier.
pub(crate) fn detect(has: &dyn Fn(&str) -> bool, m: &Manifests, non_empty: bool) -> Detection {
    // A VMfile is unambiguous and belongs to the other generator entirely.
    if let Some(name) = super::vmfile::VMFILE_NAMES.iter().find(|n| has(n)) {
        return Detection {
            vm: true,
            ..Detection::generic(name)
        };
    }
    // Compose already runs natively (`delonix compose up`), so generating a parallel
    // manifest here would leave the project with two sources of truth. Say so instead.
    //
    // All FOUR names the Compose Specification gives, not three: `compose.yml` was
    // missing, so a project carrying that spelling fell through to the generic scaffold
    // and got a `delonix-manifest.yaml` written beside it — the very outcome the
    // paragraph above says this branch prevents. The name that matched is the evidence,
    // because a warning that names a file the project does not have is not auditable.
    if let Some(name) = COMPOSE_NAMES.iter().find(|n| has(n)) {
        return Detection {
            already_served: Some("delonix compose up"),
            ..Detection::generic(name)
        };
    }
    if has("__manifest__.py") || has("odoo.conf") {
        return Detection::tpl("odoo", "__manifest__.py/odoo.conf");
    }
    if has("wp-config.php") || has("wp-content") {
        return Detection::tpl("wordpress", "wp-config.php/wp-content");
    }
    if has("manage.py") {
        return Detection::tpl("django", "manage.py");
    }
    if has("artisan") {
        return Detection::tpl("laravel", "artisan");
    }
    if let Some(text) = &m.composer_json {
        return match json_dependencies(text, &["require", "require-dev"]) {
            Some(deps) if deps.iter().any(|d| d == "laravel/framework") => {
                Detection::tpl("laravel", "composer.json (laravel/framework)")
            }
            Some(_) => Detection::unknown("composer.json (no laravel/framework dependency)"),
            None => Detection::unknown("composer.json (not a JSON object)"),
        };
    }
    if has("go.mod") {
        return Detection::tpl("go", "go.mod");
    }
    if has("Cargo.toml") {
        return Detection::tpl("rust", "Cargo.toml");
    }
    if let Some(text) = &m.package_json {
        // Read from the manifest itself, not from a lockfile or a directory name: the
        // dependency is the only thing that actually says which framework this is.
        let Some(deps) = json_dependencies(text, &["dependencies", "devDependencies"]) else {
            return Detection::unknown("package.json (not a JSON object)");
        };
        let dep = |n: &str| deps.iter().any(|d| d == n);
        if dep("next") {
            return Detection::tpl("nextjs", "package.json (next)");
        }
        if dep("@nestjs/core") {
            return Detection::tpl("nestjs", "package.json (@nestjs/core)");
        }
        if dep("fastify") {
            return Detection::tpl("node", "package.json (fastify)");
        }
        return Detection::unknown("package.json (no next, @nestjs/core or fastify dependency)");
    }
    if m.pyproject.is_some() || m.requirements.is_some() {
        let mut names = m
            .pyproject
            .as_deref()
            .map(pyproject_names)
            .unwrap_or_default();
        names.extend(
            m.requirements
                .as_deref()
                .map(requirements_txt_names)
                .unwrap_or_default(),
        );
        if names.iter().any(|n| n == "django") {
            return Detection::tpl("django", "pyproject.toml/requirements.txt (django)");
        }
        if names.iter().any(|n| n == "fastapi") {
            return Detection::tpl("fastapi", "pyproject.toml/requirements.txt (fastapi)");
        }
        return Detection::unknown(
            "pyproject.toml/requirements.txt (no django or fastapi requirement)",
        );
    }
    if has("haproxy.cfg") {
        return Detection::tpl("haproxy", "haproxy.cfg");
    }
    if has("nginx.conf") {
        return Detection::tpl("nginx", "nginx.conf");
    }
    // A Dockerfile is a BUILD, not a language: the generic scaffold wires it up as-is
    // instead of guessing a template that would fight with it.
    if has("Dockerfile") || has("Delonixfile") {
        return Detection::generic("Dockerfile/Delonixfile");
    }
    // A directory with files in it is NOT an empty one, and saying so was a lie the
    // user read as the audit trail: a Maven, Gradle, Rails or .NET project — none of
    // which this function reads a manifest for — was told "detected an empty directory"
    // and silently given the generic scaffold, without the `unknown` warning that
    // names `-t` as the way out. Unrecognised and empty are different answers.
    if non_empty {
        return Detection::unknown(
            "files, but none of the manifests this detection reads (package.json, \
             composer.json, pyproject.toml, requirements.txt, go.mod, Cargo.toml)",
        );
    }
    Detection::generic("an empty directory")
}

/// Whether `dir` holds anything at all. An unreadable or missing directory counts as
/// empty: `init` is about to create it.
fn non_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut e| e.next().is_some())
        .unwrap_or(false)
}

/// Detects and dispatches. `template` overrides the detection entirely — the guess is a
/// convenience, never something the user has to fight.
#[allow(clippy::too_many_arguments)]
pub fn run(
    dir: Option<std::path::PathBuf>,
    name: Option<String>,
    template: Option<String>,
    template_version: Option<String>,
    force: bool,
    up: bool,
    edge: super::scaffold::EdgeArgs,
) -> Result<()> {
    let dir = dir.unwrap_or_else(|| std::path::PathBuf::from("."));
    let d = &dir;
    let has = |f: &str| Path::new(d).join(f).exists();
    let det = detect(&has, &Manifests::read(&dir), non_empty_dir(&dir));

    if let Some(t) = &template {
        // Explicit wins. What detection would have done is still said for a VMfile, a
        // second description of the project the user should know about. A compose file
        // is not one: the template's own glue IS a compose.yaml, and one that differs
        // from it is refused by the template (`refuse_foreign_project`), never kept
        // side by side.
        if det.vm {
            super::output::warn(&super::po::tf(
                "found {evidence}, but -t {t} was given: generating the {t} template anyway \
                 — the project now has two descriptions to keep in step",
                &[("evidence", det.evidence), ("t", t)],
            ));
        }
        // ADR-0127 D4: `-t` hands over to `app new`, which writes the same
        // project and registers it on the node under its name.
        let name = super::scaffold::project_name(name, &dir);
        println!(
            "{}",
            super::po::tf(
                "using -t {t} → app new -t {t} --name {name} -d {dir}",
                &[
                    ("t", t),
                    ("name", &name),
                    ("dir", &dir.display().to_string())
                ],
            )
        );
        return super::apps::new(
            t.clone(),
            name,
            Some(dir),
            force,
            template_version,
            up,
            edge.clone(),
        );
    }

    if let Some(cmd) = det.already_served {
        super::output::warn(&super::po::tf(
            "found {evidence} — this project already runs natively with `{cmd}`; \
             generating a second manifest would give it two sources of truth",
            &[("evidence", det.evidence), ("cmd", cmd)],
        ));
        return Ok(());
    }
    if det.unknown {
        super::output::warn(&super::po::tf(
            "found {evidence} — no template exists for this project's framework; \
             writing the generic scaffold (pass -t <template> to choose one)",
            &[("evidence", det.evidence)],
        ));
    }
    let chosen = det.template.map(String::from);
    println!(
        "{}",
        super::po::tf(
            "detected {evidence} → {what}",
            &[
                ("evidence", det.evidence),
                (
                    "what",
                    &if det.vm {
                        "vm init".to_string()
                    } else {
                        match &chosen {
                            Some(t) => format!("stack init --template {t}"),
                            None => "stack init (generic scaffold)".to_string(),
                        }
                    }
                ),
            ],
        )
    );
    // Dispatches to the SAME generator the explicit commands use — this module decides
    // which one, it does not generate anything of its own.
    if det.vm {
        // `vm init` has its OWN generator (the two have the same signature but are not the
        // same function) — dispatching to the stack one would quietly produce a different
        // project than `vm init` does.
        return super::vm::init_for(
            super::scaffold::Target::Vm,
            dir,
            name,
            None,
            force,
            chosen,
            template_version,
            up,
        );
    }
    super::stack::init_for(
        super::scaffold::Target::Stack,
        dir,
        name,
        None,
        force,
        chosen,
        template_version,
        up,
        edge,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `files` are the directory's entries, so a non-empty list IS a non-empty
    /// directory — the same thing `run` measures with `non_empty_dir`.
    fn det(files: &[&'static str], m: Manifests) -> Detection {
        let owned: Vec<String> = files.iter().map(|s| s.to_string()).collect();
        let non_empty = !owned.is_empty();
        detect(&|f: &str| owned.iter().any(|x| x == f), &m, non_empty)
    }

    fn pkg(json: &str) -> Manifests {
        Manifests {
            package_json: Some(json.into()),
            ..Default::default()
        }
    }

    /// The order is the requirement, not the individual rules: a Django project also has
    /// `.py` files and a Next.js one also has `package.json`, so a broader rule that ran
    /// first would silently win and generate the wrong project next to the right code.
    #[test]
    fn the_most_specific_rule_wins_over_the_broader_one() {
        let dj = Manifests {
            requirements: Some("fastapi\n".into()),
            ..Default::default()
        };
        assert_eq!(
            det(&["manage.py", "requirements.txt"], dj).template,
            Some("django")
        );
        assert_eq!(
            det(
                &["package.json"],
                pkg(r#"{"dependencies":{"next":"16","fastify":"5"}}"#)
            )
            .template,
            Some("nextjs")
        );
        assert_eq!(
            det(
                &["package.json"],
                pkg(r#"{"dependencies":{"@nestjs/core":"12"}}"#)
            )
            .template,
            Some("nestjs")
        );
        assert_eq!(
            det(
                &["package.json"],
                pkg(r#"{"devDependencies":{"fastify":"5"}}"#)
            )
            .template,
            Some("node")
        );
        assert_eq!(det(&["go.mod"], Manifests::default()).template, Some("go"));
    }

    /// Before this, `package.json` with any content meant Fastify, `composer.json` meant
    /// Laravel and any Python manifest meant FastAPI. The manifest must NAME the framework;
    /// otherwise the answer is "unknown", not the last template left.
    #[test]
    fn a_manifest_without_a_known_framework_is_unknown() {
        let express = det(
            &["package.json"],
            pkg(r#"{"dependencies":{"express":"4"}}"#),
        );
        assert!(express.unknown && express.template.is_none());
        // The substring the old matcher looked for, in a place that is not a dependency.
        let textual = det(
            &["package.json"],
            pkg(r#"{"description":"not \"next\" at all"}"#),
        );
        assert!(textual.unknown, "a textual match must not decide");
        assert!(det(&["package.json"], pkg("not json")).unknown);

        let symfony = Manifests {
            composer_json: Some(r#"{"require":{"symfony/framework-bundle":"7"}}"#.into()),
            ..Default::default()
        };
        assert!(det(&["composer.json"], symfony).unknown);
        let laravel = Manifests {
            composer_json: Some(r#"{"require":{"laravel/framework":"^13.0"}}"#.into()),
            ..Default::default()
        };
        assert_eq!(det(&["composer.json"], laravel).template, Some("laravel"));

        let flask = Manifests {
            pyproject: Some("[project]\nname = \"x\"\ndescription = \"a fastapi-like thing\"\ndependencies = [\"flask>=3\"]\n".into()),
            ..Default::default()
        };
        assert!(
            det(&["pyproject.toml"], flask).unknown,
            "the description is not a dependency"
        );
    }

    #[test]
    fn python_manifests_are_read_where_requirements_live() {
        let names = pyproject_names(
            "[project]\ndependencies = [\n  \"Django==5.2.*\",  # web\n  'uvicorn[standard]>=0.3',\n]\n\
             [dependency-groups]\ndev = [\"pytest>=8\"]\n\
             [tool.poetry.dependencies]\npython = \"^3.12\"\nFastAPI = \"^0.115\"\n",
        );
        assert_eq!(names, vec!["django", "uvicorn", "pytest", "fastapi"]);
        assert_eq!(
            requirements_txt_names(
                "# pins\n-r base.txt\nFastAPI==0.115.0\nhttpx ; python_version>'3'\n"
            ),
            vec!["fastapi", "httpx"]
        );
    }

    /// A `VMfile` is the other generator entirely, and a compose file is already served —
    /// generating next to it would leave two sources of truth. (An explicit `-t` still
    /// wins in `run`, with a warning.)
    #[test]
    fn a_vmfile_and_compose_do_not_fall_into_the_generic_scaffold() {
        let vm = det(&["VMfile", "go.mod"], Manifests::default());
        assert!(vm.vm, "the VMfile must win even with a go.mod next to it");
        let vm = det(&["Vmfile", "go.mod"], Manifests::default());
        assert!(vm.vm, "the Vmfile spelling is the same recipe");
        assert_eq!(vm.evidence, "Vmfile");
        let compose = det(&["docker-compose.yml", "package.json"], pkg("{}"));
        assert_eq!(compose.already_served, Some("delonix compose up"));
        assert_eq!(compose.evidence, "docker-compose.yml");
        assert!(
            compose.template.is_none(),
            "nothing is generated over compose"
        );
    }

    /// A Dockerfile says how to BUILD, not which language template to impose.
    #[test]
    fn a_dockerfile_alone_uses_the_generic_scaffold() {
        let d = det(&["Dockerfile"], Manifests::default());
        assert!(d.template.is_none() && !d.vm && !d.unknown);
        assert_eq!(d.evidence, "Dockerfile/Delonixfile");
        assert_eq!(
            det(&[], Manifests::default()).evidence,
            "an empty directory"
        );
    }

    /// "an empty directory" was printed over Maven, Gradle, Rails and .NET projects —
    /// an evidence string the module promises is auditable, saying the opposite of what
    /// was on disk — and the `unknown` warning that names `-t` never fired.
    #[test]
    fn a_directory_with_files_is_never_called_empty() {
        for files in [
            &["pom.xml", "src"][..],
            &["build.gradle.kts", "settings.gradle.kts"][..],
            &["Gemfile", "config.ru"][..],
            &["App.csproj", "Program.cs"][..],
        ] {
            let d = det(files, Manifests::default());
            assert!(
                d.unknown,
                "{files:?}: must be unknown, not a silent scaffold"
            );
            assert!(
                !d.evidence.contains("empty"),
                "{files:?}: said {:?} about a directory with files in it",
                d.evidence
            );
        }
        // And the genuinely empty one still says so, without the warning.
        let empty = det(&[], Manifests::default());
        assert!(!empty.unknown && empty.evidence == "an empty directory");
    }

    /// `compose.yml` is as canonical as `compose.yaml`; it was the one name missing, so
    /// that project got a `delonix-manifest.yaml` written beside its compose file — the
    /// two sources of truth this branch exists to prevent. The evidence must name the
    /// file that actually matched, not a fixed spelling.
    #[test]
    fn every_compose_spelling_is_already_served_and_names_itself() {
        for name in [
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "docker-compose.yml",
        ] {
            let d = det(&[name], Manifests::default());
            assert_eq!(
                d.already_served,
                Some("delonix compose up"),
                "{name}: not recognised as already served"
            );
            assert!(
                d.template.is_none(),
                "{name}: nothing is generated over compose"
            );
            assert_eq!(d.evidence, name, "the evidence must name the file found");
        }
    }
}
