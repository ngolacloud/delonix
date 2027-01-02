//! `delonix appliance` — a thin verb over `vm create` (ADR-0144 D1–D4).
//!
//! It resolves a product by its short name, preflights, pulls by digest,
//! creates through `vm create`'s own handler and prints what the run measured.
//! **It holds no table of products.** Everything it knows about one is read
//! from that image's manifest: the run contract of ADR-0145 D2
//! ([`super::appliance_contract`]) and the firmware key of ADR-0145 D1. A new
//! appliance, or a new revision of one, reaches every installed `delonix`
//! through a registry push and no release of this binary.
//!
//! # What this slice does NOT do
//!
//! The wait for the product's own `ready` is phase P4. Here a `--wait` is
//! `vm create`'s: it returns when the GUEST answers, and the summary says in
//! so many words that the product itself was not checked. Saying "ready"
//! about a first boot still making certificates is the exact failure ADR-0144
//! was written against, so this slice does not say it.
//!
//! The login (ADR-0146, P5): an image whose `login` is `password=file:` gets
//! a password made here (or read from `--admin-password-file`), kept in the
//! `kind: Secret` `<vm>-admin` and handed in through the seed
//! ([`super::appliance_login`]). The other two sources are printed as the
//! contract states them; nothing is read out of the guest.

use delonix_model::{Error, Result};

use super::appliance_contract::{parse_ports, Contract};
use super::output::fmt_size;
use super::util::state_root;
use super::vmimage::{ImageFirmware, VmImage, VmImageStore};

/// The repository the products live in. Not a table OF products: the key of
/// the one repository whose tag list IS the catalogue (ADR-0147 D1 — ghcr does
/// not list repositories anonymously, so one repository per family is what
/// makes `appliance ls` possible without a login).
const APPLIANCES: &str = "appliances";

#[derive(Debug, clap::Subcommand)]
pub enum ApplianceCmd {
    /// One row per product of the official repository, read from the manifests.
    Ls {
        /// Read a repository of your own instead of the official one.
        #[arg(long, value_name = "REPOSITORY")]
        source: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// The reference a person writes, and the tag it names
// ---------------------------------------------------------------------------

/// What `--image` was asked for, taken apart without asking the registry
/// anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Asked {
    /// A full reference (`ghcr.io/…:tag`, or `…@sha256:…`), taken as is (D1).
    Reference(String),
    /// A product of the official repository, with the version the caller
    /// pinned, if any.
    Product {
        product: String,
        version: Option<String>,
    },
    /// `glpi@sha256:…`: one build of a product, pinned (ADR-0147 D1).
    Digest { product: String, digest: String },
}

/// Takes `--image` apart. A `/` means the caller named a repository, and then
/// nothing here applies to it: that is the rule `vm image pull` already
/// follows ([`super::vmimage::resolve_official_ref_local`]), and the gain of
/// repeating it is that `--image ghcr.io/me/mine:v1` keeps working.
pub(crate) fn asked_for(image: &str) -> std::result::Result<Asked, String> {
    if image.contains('/') {
        return Ok(Asked::Reference(image.to_string()));
    }
    if let Some((product, digest)) = image.split_once('@') {
        if product.is_empty() || !digest.starts_with("sha256:") || digest.len() != 71 {
            return Err(format!(
                "'{image}': a pinned build is <product>@sha256:<64 hex digits>"
            ));
        }
        if !digest["sha256:".len()..]
            .chars()
            .all(|c| c.is_ascii_hexdigit())
        {
            return Err(format!("'{image}': the digest is not hexadecimal"));
        }
        return Ok(Asked::Digest {
            product: product.to_string(),
            digest: digest.to_string(),
        });
    }
    let (product, version) = match image.split_once(':') {
        Some((p, v)) => (p, Some(v.to_string())),
        None => (image, None),
    };
    if product.is_empty() {
        return Err(format!("'{image}': no product name before the ':'"));
    }
    Ok(Asked::Product {
        product: product.to_string(),
        version,
    })
}

/// The version part of `<product>-<version>`, or `None` when the rest of the
/// tag is not a version at all.
///
/// This is what keeps `proxmox` from resolving to `proxmox-ve-9.2`: the
/// remainder `ve-9.2` does not begin with a digit, so that tag is not a build
/// of a product called `proxmox`. Four of the eleven published products share
/// the `proxmox-` prefix (ADR-0147 D4), so a prefix match alone would pick one
/// of them for a name no product has.
fn version_of<'a>(tag: &'a str, product: &str) -> Option<&'a str> {
    let rest = tag.strip_prefix(product)?.strip_prefix('-')?;
    let mut chars = rest.chars();
    // A version starts with a digit. Everything after it is what the contract
    // itself allows in a `version` (letters, digits and `. _ + -`), which is
    // what lets a legacy `-rN` build tag still resolve.
    chars.next().filter(char::is_ascii_digit)?;
    rest.chars()
        .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
        .then_some(rest)
}

/// Which tag of the repository a product (and maybe a version) names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    One(String),
    /// No tag is a build of that product. The products the repository does
    /// hold are named, so the message can list them.
    NoSuchProduct(Vec<String>),
    /// The product exists, but not at that version. The tag it does have is
    /// named: with one tag per product (ADR-0147 D2) there is exactly one.
    NoSuchVersion {
        have: Vec<String>,
    },
    /// More than one tag is a build of this product. One tag per product is
    /// ADR-0147 D2's rule for the official repository, and a repository that
    /// breaks it is reported rather than guessed at.
    Several(Vec<String>),
}

/// Resolves a product, and a version if one was pinned, against a tag list.
///
/// **Pure**, and the one place the spelling of ADR-0147 D1 is applied: what a
/// person writes is `glpi:11.0.9`, what the registry stores is `glpi-11.0.9`.
pub(crate) fn pick_tag(tags: &[String], product: &str, version: Option<&str>) -> Pick {
    let mine: Vec<&String> = tags
        .iter()
        .filter(|t| version_of(t, product).is_some())
        .collect();
    if mine.is_empty() {
        return Pick::NoSuchProduct(products_in(tags));
    }
    match version {
        None => match mine.as_slice() {
            [one] => Pick::One((*one).clone()),
            several => Pick::Several(several.iter().map(|t| (*t).to_string()).collect()),
        },
        Some(want) => match mine.iter().find(|t| version_of(t, product) == Some(want)) {
            Some(t) => Pick::One((*t).clone()),
            None => Pick::NoSuchVersion {
                have: mine.iter().map(|t| (*t).to_string()).collect(),
            },
        },
    }
}

/// The product names a tag list holds, each once, in order.
///
/// A tag is `<product>-<version>`, and the split is at the LAST `-` that a
/// version follows — `proxmox-backup-server-4.2` is the product
/// `proxmox-backup-server` at `4.2`, not `proxmox` at `backup-server-4.2`.
pub(crate) fn products_in(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let Some((product, _)) = tag.rsplit_once('-') else {
            continue;
        };
        if version_of(tag, product).is_none() {
            continue;
        }
        if !out.iter().any(|p| p == product) {
            out.push(product.to_string());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Preflight: every refusal that can be made BEFORE a byte is downloaded (D2.2)
// ---------------------------------------------------------------------------

/// What the preflight found. A refusal stops the run before the pull; a
/// warning is printed and the run goes on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Finding {
    Refuse(String),
    Warn(String),
}

/// What the host and the manifest say, as numbers. Taken as an argument so the
/// decision is a pure function of them: a 10 GiB download is never the way a
/// person learns that it does not fit, and the test for that must not need a
/// full disk.
#[derive(Debug, Clone)]
pub(crate) struct Host {
    /// Free bytes on the filesystem holding the image store.
    pub(crate) store_free: Option<u64>,
    /// `MemAvailable`, in bytes.
    pub(crate) mem_available: Option<u64>,
}

/// Everything the preflight judges, decided from the manifest and the host
/// alone. **Pure.**
///
/// `download` is what the pull will fetch, and is `None` when the image is
/// already in the store — there is then no download to refuse.
pub(crate) fn preflight(
    host: &Host,
    download: Option<u64>,
    memory_bytes: Option<u64>,
    firmware: Option<ImageFirmware>,
    backend: Option<&str>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    // The disk, first and as a REFUSAL: it is the only one of these that is
    // certain to make the run fail, and the whole point of judging it here is
    // that the failure would otherwise arrive at the end of a long download.
    if let (Some(free), Some(want)) = (host.store_free, download) {
        if free < want {
            out.push(Finding::Refuse(format!(
                "the image store has {} free and the download is {}",
                fmt_size(free),
                fmt_size(want)
            )));
        }
    }
    // Memory is a WARNING, not a refusal: `MemAvailable` moves between this
    // check and the boot, the guest may be fine with less than its default,
    // and refusing on it would make an appliance unstartable on a busy host
    // that would in fact have run it.
    if let (Some(avail), Some(want)) = (host.mem_available, memory_bytes) {
        if avail < want {
            out.push(Finding::Warn(format!(
                "the image asks for {} and the host has {} available",
                fmt_size(want),
                fmt_size(avail)
            )));
        }
    }
    if let Some(why) = firmware_refusal(firmware, backend) {
        out.push(Finding::Refuse(why));
    }
    out
}

/// A backend that cannot boot the image's firmware, refused by name.
///
/// The same decision `vm create` makes in `backend_for_image_firmware`
/// (ADR-0145 D1) — made HERE as well, and deliberately: `vm create` sees the
/// firmware key only once the image is in the store, so on its own it refuses
/// a 2 GiB download's worth of minutes too late. Only `bios` decides anything:
/// a `uefi` image and an image with no key change nothing, because either
/// backend boots a disk that carries both.
pub(crate) fn firmware_refusal(
    firmware: Option<ImageFirmware>,
    backend: Option<&str>,
) -> Option<String> {
    if firmware != Some(ImageFirmware::Bios) {
        return None;
    }
    let named = backend?;
    let canonical = delonix_vm::valid_backend_name(named).unwrap_or(named);
    (canonical == "cloud-hypervisor").then(|| {
        "this image boots only through BIOS (io.delonix.vmimage.firmware: bios) and \
         Cloud Hypervisor boots only through UEFI, so it would never boot there — \
         name no backend and it lands on libvirt, or write --backend libvirt"
            .to_string()
    })
}

/// The backend the run will use when the caller named none: libvirt for a BIOS
/// image, and otherwise whatever `vm create` would have picked (`None`).
pub(crate) fn backend_for(firmware: Option<ImageFirmware>, asked: Option<&str>) -> Option<String> {
    match asked {
        Some(b) => Some(b.to_string()),
        None if firmware == Some(ImageFirmware::Bios) => Some("libvirt".to_string()),
        None => None,
    }
}

// ---------------------------------------------------------------------------
// How the host reaches the product (A3)
// ---------------------------------------------------------------------------

/// The host port a guest port is published on, or `None` when a hundred
/// candidates in a row are all held.
///
/// The first candidate is the guest's own number when it is unprivileged, and
/// otherwise that number plus 8000 — which is not invented here: it is what
/// `vm_publish`'s own refusal already tells a person to type when they ask for
/// a privileged port (`asked.retry(port + 8000, …)`), so a glpi on 443 is
/// reached at 8443, the number the ADR's own example prints.
pub(crate) fn host_port_for(guest: u16, free: &dyn Fn(u16) -> bool) -> Option<u16> {
    let first = if guest >= 1024 { guest } else { guest + 8000 };
    (0..100u16)
        .filter_map(|n| first.checked_add(n))
        .find(|p| free(*p))
}

/// What one run publishes, and what it leaves for the person to publish
/// themselves.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Publish {
    /// `127.0.0.1:8443:443/tcp` specs for `vm create --publish`.
    pub(crate) specs: Vec<String>,
    /// `(name, guest port)` of every port NOT published, so the summary can
    /// print the `vm update --publish-add` line for them.
    pub(crate) left: Vec<(String, u16)>,
    /// The host port the URL is built on.
    pub(crate) url_port: Option<u16>,
}

/// Only the UI port, on loopback (A3). The other declared ports are listed,
/// not published: for wazuh they are agent and API ports on a loopback the
/// agents that need them cannot reach anyway.
///
/// **Pure** in everything but `free`, which is the one question only the host
/// can answer.
pub(crate) fn publish_plan(ports: &str, free: &dyn Fn(u16) -> bool) -> Publish {
    let declared = parse_ports(ports).unwrap_or_default();
    let mut out = Publish {
        specs: Vec::new(),
        left: Vec::new(),
        url_port: None,
    };
    for (i, (name, port, proto)) in declared.iter().enumerate() {
        match (i, host_port_for(*port, free)) {
            (0, Some(host)) => {
                out.specs.push(format!("127.0.0.1:{host}:{port}/{proto}"));
                out.url_port = Some(host);
            }
            _ => out.left.push((name.clone(), *port)),
        }
    }
    out
}

/// What a VM that already exists publishes, read back from its record instead
/// of planned again.
///
/// A re-run used to plan: the VM's own port was held (by the VM), so the plan
/// moved to the next free one, waited there for a product nobody was
/// forwarding, and ended in DX-8503 with the product up — measured on wazuh,
/// which answered on 8445 while the run asked on 8446.
///
/// `recorded` are canonical specs. The URL is only built on a port that
/// 127.0.0.1 reaches: one bound to a single other address is published, and
/// not there. **Pure.**
pub(crate) fn published_already(ports: Option<&str>, recorded: &[String]) -> Publish {
    let taken: Vec<(u16, u16, bool)> = recorded
        .iter()
        .filter_map(|s| {
            let (addr, host, guest, _) = delonix_sdn::parse_publish_addr(s).ok()?;
            let bind = delonix_sdn::publish_bind_addr(addr.as_deref());
            let on_loopback = matches!(bind.as_str(), "127.0.0.1" | "0.0.0.0");
            Some((guest.parse().ok()?, host.parse().ok()?, on_loopback))
        })
        .collect();
    let declared = ports.and_then(|p| parse_ports(p).ok()).unwrap_or_default();
    Publish {
        specs: recorded.to_vec(),
        url_port: declared.first().and_then(|(_, ui, _)| {
            taken
                .iter()
                .find(|(guest, _, near)| guest == ui && *near)
                .map(|(_, host, _)| *host)
        }),
        left: declared
            .into_iter()
            .filter(|(_, port, _)| !taken.iter().any(|(guest, _, _)| guest == port))
            .map(|(name, port, _)| (name, port))
            .collect(),
    }
}

/// The URL the summary prints: the scheme comes from the contract's own
/// `ready` check, which is the only place the image says whether its UI speaks
/// http or https. Without a `ready` key there is nothing to go on, and the
/// summary prints the address without inventing a scheme.
pub(crate) fn url_for(ready: Option<&str>, host_port: u16) -> Option<String> {
    let scheme = match ready?.split(':').next()? {
        "https" => "https",
        "http" => "http",
        _ => return None,
    };
    let path = ready?.splitn(3, ':').nth(2).unwrap_or("/");
    Some(format!("{scheme}://127.0.0.1:{host_port}{path}"))
}

// ---------------------------------------------------------------------------
// What the VM remembers, and what a re-run does with it (D1, D3)
// ---------------------------------------------------------------------------

/// `delonix.io/appliance` on the VM record: `<product>@<digest>` (D1). It is
/// what makes a re-run decidable — the same name with a DIFFERENT image has to
/// be refused, and the only honest way to know is to have written down what
/// the VM was booted from.
pub(crate) const ANNOTATION: &str = "delonix.io/appliance";

/// What a re-run of the same `--name` may do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rerun {
    /// No VM of that name: create it.
    Create,
    /// The same product, the same digest: `vm create`'s own auto-recover
    /// starts it if it is stopped, and the summary is printed again (D3).
    Same,
    /// The same product at another build. Allowed, and SAID: a person who
    /// re-runs after a rebuild gets the VM they have, not a surprise upgrade,
    /// because `vm create` auto-recovers the existing disk.
    OtherDigest { was: String },
    /// Another product entirely. Refused, naming both (D3).
    OtherProduct { was: String },
    /// A VM this verb did not make: the name is taken, and there is no product
    /// to name. Refused.
    NotAnAppliance,
}

/// What the annotation of an existing VM allows. **Pure.**
///
/// `recorded` is the annotation as the record holds it: `None` when there is no
/// VM of that name, empty for a VM that is not an appliance at all — which is
/// still a refusal, because the name is taken by something this verb did not
/// create and must not adopt.
pub(crate) fn rerun(recorded: Option<&str>, product: &str, digest: &str) -> Rerun {
    let Some(was) = recorded else {
        return Rerun::Create;
    };
    let (was_product, was_digest) = match was.split_once('@') {
        Some(pair) => pair,
        None => (was, ""),
    };
    if was_product.is_empty() {
        Rerun::NotAnAppliance
    } else if was_product != product {
        Rerun::OtherProduct {
            was: was_product.to_string(),
        }
    } else if was_digest != digest {
        Rerun::OtherDigest {
            was: was_digest.to_string(),
        }
    } else {
        Rerun::Same
    }
}

// ---------------------------------------------------------------------------
// The summary (D2.6)
// ---------------------------------------------------------------------------

/// Everything one run measured, so the summary is a function of it.
#[derive(Debug, Default, Clone)]
pub(crate) struct Measured {
    pub(crate) url: Option<String>,
    pub(crate) guest_ip: Option<String>,
    pub(crate) login: Option<String>,
    pub(crate) vm: String,
    /// `(name, guest port)` of each declared port left unpublished.
    pub(crate) left: Vec<(String, u16)>,
    /// Whether the image declares a `ready` check at all. The note the
    /// summary prints is NOT the same sentence in the two cases, and saying
    /// "declares no ready check" about an image that declares one is exactly
    /// the claim this verb exists to stop making: measured on 2026-12-19,
    /// glpi declares `http:web:/`, and the first draft of this summary told
    /// the reader it declared none.
    pub(crate) declares_ready: bool,
    /// `true` when the product's own check was NOT what this run waited for:
    /// no `ready` key, a check nothing here could prove, or `--no-wait-ready`.
    /// Phase P4 is what made it stop being always `true`.
    pub(crate) product_unchecked: bool,
    /// Why a declared check could not be proved from this host, when that is
    /// what happened. The summary says WHICH of the two it was.
    pub(crate) unprovable: Option<super::appliance_ready::Unprovable>,
}

/// The summary's lines. **Pure**, and it leaves a field with nothing to say
/// OUT rather than printing it as `-` (D2.6): a `-` in a login column is read
/// as "there is no login", and on these images there always is one.
pub(crate) fn summary_lines(m: &Measured) -> Vec<String> {
    // One row builder, so the columns line up by FORMATTING and not by runs of
    // spaces inside the literals (`architecture.rs`'s
    // `no_message_carries_the_indentation_of_its_source_line`, which this
    // summary tripped on its first run).
    let row = |label: &str, value: &str| format!("  {label:<8} {value}");
    let mut out = Vec::new();
    match (&m.url, &m.guest_ip) {
        (Some(url), _) => out.push(row("url", url)),
        (None, Some(ip)) => out.push(row("address", ip)),
        (None, None) => {}
    }
    if let Some(login) = &m.login {
        out.push(row("login", login));
    }
    out.push(row("console", &format!("delonix vm console {}", m.vm)));
    for (name, port) in &m.left {
        out.push(row(
            name,
            &format!("delonix vm update {} --publish-add {port}:{port}", m.vm),
        ));
    }
    if m.product_unchecked {
        out.push(String::new());
        out.push(
            match (m.declares_ready, &m.unprovable) {
                // Trap 1 of `appliance_ready`: the publish forwarder answers
                // on the host side whether or not the guest listens, so a
                // `tcp:` connect from here is not evidence of anything.
                (_, Some(super::appliance_ready::Unprovable::TcpThroughForwarder)) => super::po::t(
                    "note: the guest answered, but the product itself was not checked — this image's check is a tcp connect, which a published port answers whether or not the guest listens",
                ),
                // Declared, and nothing published leads to the named port.
                (_, Some(super::appliance_ready::Unprovable::NoHostPath)) => super::po::t(
                    "note: the guest answered, but the product itself was not checked — this run published no host port for the port its check names",
                ),
                // The person asked not to wait. Said as their own choice, so
                // nobody reads it as the engine having failed at something.
                (true, None) => super::po::t(
                    "note: the guest answered, but the product itself was not checked — --no-wait-ready was given",
                ),
                (false, None) => super::po::t(
                    "note: the guest answered, but the product itself was not checked — this image declares no ready check",
                ),
            }
            .to_string(),
        );
    }
    out
}

/// How the contract's `login` reads in the summary. The password is NEVER
/// printed, only where it is (ADR-0146).
///
/// `recorded` is the VM record's `credentials:`. When it names a secret, that
/// is the answer, whatever the contract says: the verb handed that password in
/// (D1), and `vm ls --credentials --reveal` prints it. A `file:` login with
/// nothing recorded is a VM this engine did not give one to — created before
/// P5, or by `vm create` — and the summary says so instead of pointing at a
/// path the image deletes once it has read it.
///
/// A `generated:` login (D2) is the appliance's own, made on the VM: the line
/// names where, then the command that prints it — the engine never holds it,
/// so there is no secret to point at instead.
pub(crate) fn login_line(
    login: &str,
    recorded: Option<&delonix_compute::credentials::CredentialsSpec>,
    vm: &str,
) -> Option<String> {
    use super::appliance_login::{parse, Source};
    let l = parse(login)?;
    if let Some(secret) = recorded.and_then(|c| c.password.as_ref()) {
        let user = recorded.and_then(|c| c.user.as_deref()).unwrap_or(&l.user);
        return Some(super::po::tf(
            "{user}  (secret {secret})  delonix vm ls --credentials --reveal",
            &[("user", user), ("secret", &secret.secret)],
        ));
    }
    // Through the catalogue, one key per sentence: these are sentences, not
    // labels, and a sentence assembled in Rust can never be translated.
    Some(match l.source {
        Source::File(_) => super::po::tf(
            "{user}  (this engine handed this VM no password: it holds none for it)",
            &[("user", &l.user)],
        ),
        Source::Generated(path) => super::po::tf(
            "{user}  (made on the VM, in {path})  {command}",
            &[
                ("user", &l.user),
                ("path", &path),
                (
                    "command",
                    &super::appliance_login::reveal_command(vm, &path),
                ),
            ],
        ),
        // D3: every copy of the image shares this login, so the line says so
        // in ADR-0048's own words — the SAME catalogue entry `vm ls
        // --credentials` prints — and puts them where a password would stand,
        // so nobody reads the default as this VM's own. The value is not
        // printed: an unchanged default IS the live password, and ADR-0048
        // shows one only under `--reveal`.
        Source::BuildDefault(_) => format!(
            "{}  {}",
            l.user,
            super::po::t("(vendor default — change it)")
        ),
    })
}

// ---------------------------------------------------------------------------
// The flags, and the run
// ---------------------------------------------------------------------------

/// The appliance's own flags. Everything else a person writes is `vm create`'s
/// and is passed through unchanged (D1) — this struct does not restate them,
/// so a flag added to `vm create` needs no change here.
#[derive(Debug, clap::Args)]
pub struct ApplianceArgs {
    /// The product: `glpi`, `glpi:11.0.9`, `glpi@sha256:…`, or a full
    /// reference of your own. `delonix appliance ls` lists them.
    #[arg(long, value_name = "PRODUCT")]
    pub image: Option<String>,
    /// Name of the VM (default: the product's own name).
    #[arg(long)]
    pub name: Option<String>,
    /// Print the digest, the preflight's numbers and the `vm create` this
    /// amounts to. Pulls nothing and creates nothing.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// With `--dry-run`: print the `kind: VirtualMachine` this run is equal to,
    /// for `stack apply -f`, instead of the `vm create` line.
    #[arg(
        short = 'o',
        long = "output",
        value_name = "FORMAT",
        requires = "dry_run"
    )]
    pub output: Option<super::appliance_document::DocumentFormat>,
    /// Publish nothing: the summary then gives the guest's own address.
    #[arg(long = "no-publish", conflicts_with = "publish")]
    pub no_publish: bool,
    /// Publish exactly these instead of the UI port, `vm create --publish`'s
    /// own spelling (repeatable).
    #[arg(long = "publish", short = 'p', value_name = "SPEC")]
    pub publish: Vec<String>,
    /// Refuse an image not signed by this key, as `vm image pull --verify`
    /// does (A5).
    #[arg(long, value_name = "KEY")]
    pub verify: Option<std::path::PathBuf>,
    /// vCPUs (default: the image's own).
    #[arg(long)]
    pub vcpus: Option<u32>,
    /// Memory (default: the image's own).
    #[arg(long)]
    pub memory: Option<String>,
    /// Disk size, whole GiB (default: the image's own).
    #[arg(long = "disk-size")]
    pub disk_size_gib: Option<u32>,
    /// `cloud-hypervisor`|`libvirt` (default: what the image's firmware can
    /// boot on).
    #[arg(long)]
    pub backend: Option<String>,
    /// Ingress network for the tap.
    #[arg(long, default_value = "ingress")]
    pub network: String,
    /// Isolation namespace.
    #[arg(long)]
    pub namespace: Option<String>,
    /// libvirt only: `user`|`nat`|`bridge`.
    #[arg(long = "net-mode")]
    pub net_mode: Option<String>,
    /// Bridge name (net-mode=bridge) or libvirt network (nat).
    #[arg(long)]
    pub bridge: Option<String>,
    /// Static IP (libvirt nat mode).
    #[arg(long)]
    pub ip: Option<String>,
    /// Authorized public SSH key, repeatable.
    #[arg(long = "ssh-key")]
    pub ssh_keys: Vec<String>,
    /// Seconds to wait for the guest to answer (default 300).
    // More than `vm create`'s 120: TrueNAS SCALE took 137 s to answer for the
    // first time, with one build running beside it (2026-12-21).
    #[arg(long = "boot-timeout", default_value_t = 300)]
    pub boot_timeout: u64,
    /// Seconds to wait for the PRODUCT's own `ready` check, after the guest
    /// answers. Default: the image's measured `ready-timeout`, or 900.
    #[arg(long = "ready-timeout")]
    pub ready_timeout: Option<u64>,
    /// Return as soon as the guest answers, without waiting for the product's
    /// own check. The summary then says the product was not checked.
    #[arg(long = "no-wait-ready")]
    pub no_wait_ready: bool,
    /// Throwaway VM: destroy it as soon as it is stopped.
    #[arg(long = "rm")]
    pub rm: bool,
    /// Hand the image this admin password, read from a file and never from the
    /// command line, instead of one made for the VM. Only for an image that
    /// reads one (its login is `password=file:`).
    #[arg(long = "admin-password-file", value_name = "FILE")]
    pub admin_password_file: Option<std::path::PathBuf>,
}

pub fn run(args: ApplianceArgs, action: Option<ApplianceCmd>) -> Result<()> {
    match action {
        Some(ApplianceCmd::Ls { source }) => cmd_ls(source.as_deref()),
        None => cmd_up(args),
    }
}

/// The repository the official appliances live in.
fn official_source(source: Option<&str>) -> Result<String> {
    match source {
        Some(s) => Ok(s.to_string()),
        None => super::vmimage::resolve_official_ref_local(APPLIANCES).ok_or_else(|| {
            Error::Invalid(super::po::t("no official appliance repository is configured").into())
        }),
    }
}

/// What a REMOTE manifest says about its image, read through the pull's own
/// reader ([`super::vmimage::apply_pulled_annotations`]) rather than by
/// picking annotations apart here. One reader means `appliance` cannot drift
/// from what `vm image pull` would have recorded — including the rule that a
/// malformed key is dropped and the rest kept.
fn remote_image(a: &std::collections::BTreeMap<String, String>) -> VmImage {
    super::vmimage::apply_pulled_annotations(VmImage::default(), a)
}

/// `appliance ls` (D4): one row per product, read from the manifests. **No
/// product is named in this code** — the rows are whatever the repository
/// holds.
fn cmd_ls(source: Option<&str>) -> Result<()> {
    let source = official_source(source)?;
    let root = state_root();
    let mut tags = delonix_oci::registry::list_remote_tags(&root, &source)?;
    tags.sort();
    let store = VmImageStore::open(&root)?;
    let local = store.list().unwrap_or_default();
    let mut t = super::output::Table::new(&[
        "PRODUCT",
        "VERSION",
        "TITLE",
        "CLOUD-INIT",
        "VCPU",
        "MEMORY",
        "FIRMWARE",
        "READY",
        "SIZE",
        "IN STORE",
    ]);
    let dash = || "-".to_string();
    let mut unread = Vec::new();
    let read = delonix_oci::registry::describe_remote_artifacts(&root, &source, &tags);
    for (tag, artifact) in tags.iter().zip(read) {
        let a = match artifact {
            Ok(a) => a,
            Err(e) => {
                unread.push((tag.clone(), e.to_string()));
                // A tag whose manifest cannot be read still gets its row: a
                // listing that hides a product because one HTTP call failed would
                // be worse than one that admits it does not know. The same rule
                // `vm image ls-remote` follows.
                let mut row = vec![tag.clone()];
                row.extend(std::iter::repeat_with(dash).take(9));
                t.row(row);
                continue;
            }
        };
        let img = remote_image(&a.annotations);
        let c = img.appliance.as_ref();
        t.row(vec![
            c.map(|c| c.product.clone()).unwrap_or_else(|| tag.clone()),
            c.and_then(|c| c.version.clone()).unwrap_or_else(dash),
            c.and_then(|c| c.title.clone()).unwrap_or_else(dash),
            match img.cloud_init {
                Some(true) => "yes".into(),
                Some(false) => "no".into(),
                None => dash(),
            },
            img.default_vcpus
                .map(|v| v.to_string())
                .unwrap_or_else(dash),
            img.default_memory.clone().unwrap_or_else(dash),
            img.firmware
                .map(|f| f.as_str().to_string())
                .unwrap_or_else(dash),
            match c.and_then(|c| c.ready.as_deref()) {
                Some(_) => "yes".into(),
                None => "no".into(),
            },
            fmt_size(a.size),
            match local.iter().any(|i| i.digest == a.digest) {
                true => "yes".into(),
                false => "no".into(),
            },
        ]);
    }
    t.print();
    super::vmimage::warn_unread(&unread);
    Ok(())
}

/// One manifest, read once.
///
/// `vm image ls-remote`'s own reader asks for the manifest and then asks again
/// for the blobs; here the question is asked once, because a resolve that
/// takes two round trips can see a tag move between them — which is the exact
/// thing pinning by digest exists to prevent.
///
/// The TWO digests are kept apart on purpose, because they answer different
/// questions. `pinned` names the manifest, and is what the pull is made from
/// and what the VM records (ADR-0147 D1: "the digest is the immutable name of
/// a build"). `disk` is the first layer's, which is the sha256 of the qcow2
/// itself and so is what a local [`VmImage::digest`] can be compared against.
struct Look {
    /// The reference pinned to the manifest's digest: `<repo>@sha256:…`.
    pinned: String,
    manifest_digest: String,
    disk_digest: String,
    /// Bytes a pull fetches: every layer of a layered image, the disk alone
    /// for a single-layer one — the same sum `describe_remote_artifact` makes.
    size: u64,
    image: VmImage,
}

fn look(root: &std::path::Path, reference: &str) -> Result<Look> {
    let s = delonix_oci::registry::open_artifact(root, reference)?;
    let first = s.layers.first().ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "'{reference}' has no layers: it is not a VM image",
            &[("reference", reference)],
        ))
    })?;
    let layered = s
        .artifact_type
        .as_deref()
        .is_some_and(|t| t == super::vmimage::VM_IMAGE_V2_ARTIFACT_TYPE);
    Ok(Look {
        pinned: s.pinned.clone(),
        manifest_digest: s.manifest_digest.clone(),
        disk_digest: first.digest.clone(),
        size: match layered {
            true => s.layers.iter().map(|l| l.size).sum(),
            false => first.size,
        },
        image: remote_image(&s.annotations),
    })
}

/// The local image this manifest was already pulled into, if any.
///
/// **Both digests are compared, and that is not belt and braces.** A record
/// written by a LAYERED pull (ADR-0126 D4) keeps the manifest's digest, and
/// one written by a single-layer pull keeps the sha256 of the qcow2, which is
/// the first layer's. Comparing only the layer's was measured wrong on
/// 2026-12-19: the glpi already in the store was reported as a 755.7 MiB
/// download on every re-run, and the real path would have fetched it again.
/// No test caught that — only running the verb twice did.
fn in_store<'a>(local: &'a [VmImage], l: &Look) -> Option<&'a VmImage> {
    local
        .iter()
        .find(|i| i.digest == l.manifest_digest || i.digest == l.disk_digest)
}

/// What the resolve settled, before anything is downloaded.
struct Resolved {
    /// The reference the pull is made from: pinned to a digest.
    pinned: String,
    /// The product's short name: the VM's default name, and its annotation.
    product: String,
    /// What goes on the record — the manifest's digest, the immutable name of
    /// a build.
    digest: String,
    /// Bytes a pull would fetch. `None`: the image is already in the store.
    download: Option<u64>,
    /// The local image's name, when it is already in the store.
    local: Option<String>,
    image: VmImage,
    /// Said out loud by the summary: the registry could not be reached and
    /// this came from the store (D2.1).
    offline: bool,
}

/// Step 1 of D2: resolve, reading the manifest and only the manifest.
fn resolve(asked: &Asked) -> Result<Resolved> {
    let root = state_root();
    let local = VmImageStore::open(&root)?.list().unwrap_or_default();
    let source = official_source(None)?;
    let repo = match source.rfind('/') {
        Some(slash) => match source[slash..].find(':') {
            Some(colon) => source[..slash + colon].to_string(),
            None => source.clone(),
        },
        None => source.clone(),
    };

    // A reference of the caller's own is taken as is (D1): nothing here knows
    // better than a person who typed a registry.
    let (reference, product) = match asked {
        Asked::Reference(r) => (r.clone(), None),
        Asked::Digest { product, digest } => (format!("{repo}@{digest}"), Some(product.clone())),
        Asked::Product { product, version } => {
            let tags = match delonix_oci::registry::list_remote_tags(&root, &repo) {
                Ok(t) => t,
                // D2.1: an image already in the store whose `product` matches
                // is used, and the summary says so. Somebody with the image
                // already pulled is not helped by a DNS error.
                Err(e) => return from_store(&local, product, version.as_deref(), e.into()),
            };
            let tag = tag_or_refuse(&tags, product, version.as_deref())?;
            (format!("{repo}:{tag}"), Some(product.clone()))
        }
    };

    let l = look(&root, &reference)?;
    let product = product
        .or_else(|| l.image.appliance.as_ref().map(|c| c.product.clone()))
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "'{reference}' carries no io.delonix.appliance.product, so it is not an \
                 appliance — `delonix vm create` boots any other image",
                &[("reference", &reference)],
            ))
        })?;
    let already = in_store(&local, &l);
    Ok(Resolved {
        pinned: l.pinned,
        product,
        digest: l.manifest_digest,
        download: already.is_none().then_some(l.size),
        local: already.map(|i| i.name.clone()),
        image: l.image,
        offline: false,
    })
}

/// [`pick_tag`], with each of its answers turned into the refusal a person
/// reads. Separated from the picking itself so the picking stays pure and the
/// wording stays testable.
fn tag_or_refuse(tags: &[String], product: &str, version: Option<&str>) -> Result<String> {
    match pick_tag(tags, product, version) {
        Pick::One(tag) => Ok(tag),
        Pick::NoSuchProduct(have) => Err(Error::Invalid(super::po::tf(
            "no appliance called '{product}' — this repository publishes: {have}\n\
             \n\
             see them with:\n\
             \x20 delonix appliance ls",
            &[("product", product), ("have", &have.join(", "))],
        ))),
        Pick::NoSuchVersion { have } => Err(Error::Invalid(super::po::tf(
            "'{product}' is not published at that version — the published tag is {have}",
            &[("product", product), ("have", &have.join(", "))],
        ))),
        Pick::Several(tags) => Err(Error::Invalid(super::po::tf(
            "'{product}' has more than one tag ({tags}), and this verb resolves by the one tag \
             a product has — name the version you want",
            &[("product", product), ("tags", &tags.join(", "))],
        ))),
    }
}

/// D2.1's fallback: the registry could not be reached, so an image already in
/// the store whose `product` matches is used.
fn from_store(
    local: &[VmImage],
    product: &str,
    version: Option<&str>,
    why: Error,
) -> Result<Resolved> {
    let mut mine: Vec<&VmImage> = local
        .iter()
        .filter(|i| {
            i.appliance.as_ref().is_some_and(|c| {
                c.product == product && version.is_none_or(|v| c.version.as_deref() == Some(v))
            })
        })
        .collect();
    // The newest, when a store holds two builds of the same product.
    mine.sort_by_key(|i| i.created_unix);
    let Some(img) = mine.pop() else {
        return Err(why);
    };
    Ok(Resolved {
        pinned: img.name.clone(),
        product: product.to_string(),
        digest: img.digest.clone(),
        download: None,
        local: Some(img.name.clone()),
        image: img.clone(),
        offline: true,
    })
}

/// Free bytes on the filesystem holding `path`, via `statvfs(3)`.
///
/// `None` when the call fails, and the caller must not read that as "full" OR
/// as "room enough": [`preflight`] judges nothing it cannot measure, which is
/// the same rule `prune::filesystem_used_pct` follows for the same reason.
fn free_bytes(path: &std::path::Path) -> Option<u64> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: `statvfs` fills a plain C struct of integers; all-zero is valid.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated string that outlives the
    // call, and `st` is a fully-owned, correctly-sized destination.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // `f_bavail`, not `f_bfree`: the blocks THIS user may write, which is what
    // a rootless pull actually gets.
    (st.f_bavail as u64).checked_mul(st.f_frsize as u64)
}

/// The host as the preflight sees it.
fn host_now(store_dir: &std::path::Path) -> Host {
    Host {
        store_free: free_bytes(store_dir),
        mem_available: delonix_node::mem_available_mib().map(|m| m * 1024 * 1024),
    }
}

/// `delonix appliance --image <product>` (D2): resolve, preflight, pull,
/// create, summary.
fn cmd_up(args: ApplianceArgs) -> Result<()> {
    let Some(image) = args.image.as_deref() else {
        return Err(Error::Invalid(
            super::po::t("name a product with --image, or list them with `delonix appliance ls`")
                .into(),
        ));
    };
    let asked = asked_for(image).map_err(|why| Error::Invalid(super::po::t_dyn(&why)))?;
    // Before the registry is asked anything: a flag with no declarative form
    // is wrong whatever the image turns out to be.
    if args.output.is_some() {
        super::appliance_document::refuse_undeclarable(&args)?;
    }
    let r = resolve(&asked)?;
    let name = args.name.clone().unwrap_or_else(|| r.product.clone());
    // What the engine and every message call it: `<ns>/<name>` outside
    // `default`. The bare name is only for the `vm create` this run makes,
    // which takes the namespace beside it.
    let at =
        delonix_compute::vm::scoped_vm_name(args.namespace.as_deref().unwrap_or("default"), &name);
    let contract = r.image.appliance.clone().unwrap_or_default();

    // What the VM already is, BEFORE anything is pulled: a name held by
    // another product is a refusal, and refusing it after a 2 GiB download
    // would be the same insult the preflight exists to avoid (D3).
    let existing = recorded_appliance(&at);
    let rerun_is = rerun(existing.as_deref(), &r.product, &r.digest);
    match &rerun_is {
        Rerun::OtherProduct { was } => {
            return Err(Error::Invalid(super::po::tf(
                "VM '{name}' is a {was}, not a {product} — give this one another --name, or \
                 remove it with `delonix vm rm {name}`",
                &[("name", &at), ("was", was), ("product", &r.product)],
            )))
        }
        Rerun::NotAnAppliance => {
            return Err(Error::Invalid(super::po::tf(
                "VM '{name}' exists and is not an appliance — give this one another --name, or \
                 remove it with `delonix vm rm {name}`",
                &[("name", &at)],
            )))
        }
        Rerun::OtherDigest { was } => eprintln!(
            "{}",
            super::po::tf(
                "VM '{name}' was created from another build of {product} ({was}) and keeps its \
                 own disk: this run does not upgrade it",
                &[("name", &at), ("product", &r.product), ("was", was)],
            )
        ),
        Rerun::Same | Rerun::Create => {}
    }

    let memory = args
        .memory
        .clone()
        .or_else(|| r.image.default_memory.clone());
    let backend = backend_for(r.image.firmware, args.backend.as_deref());
    let findings = preflight(
        &host_now(&state_root()),
        r.download,
        memory.as_deref().and_then(delonix_volume::parse_size_bytes),
        r.image.firmware,
        backend.as_deref(),
    );
    let refused: Vec<&String> = findings
        .iter()
        .filter_map(|f| match f {
            Finding::Refuse(why) => Some(why),
            Finding::Warn(_) => None,
        })
        .collect();
    if let Some(first) = refused.first() {
        return Err(Error::Invalid(super::po::t_dyn(first)));
    }
    for f in &findings {
        if let Finding::Warn(why) = f {
            eprintln!("{} {}", super::po::t("warning:"), super::po::t_dyn(why));
        }
    }

    // What the host publishes, decided before the pull so `--dry-run` can
    // print it and so a held port is refused with nothing downloaded (D2.2).
    let plan = publish_for(&args, contract.ports.as_deref(), &name)?;

    // Before the login is planned: that would make a password, and a document
    // has no use for one.
    if args.output.is_some() {
        return print_document(&r, &contract, &args, &name, &memory, &backend, &plan);
    }

    // The login (ADR-0146 D1), decided before the pull for the same reason: a
    // file that is refused, or a secret of that name that is someone else's,
    // costs no download. Only for a VM about to be CREATED — one that exists
    // was given its login on its own first boot, and keeps it.
    let delivery = match rerun_is {
        Rerun::Create => super::appliance_login::plan(
            contract.login.as_deref(),
            &at,
            args.admin_password_file.as_deref(),
        )?,
        _ if args.admin_password_file.is_some() => {
            return Err(Error::Invalid(super::po::tf(
                "--admin-password-file: VM '{name}' already exists and keeps the login its first boot set — to change it, change it in the product",
                &[("name", &at)],
            )))
        }
        _ => None,
    };

    if args.dry_run {
        let seed = delivery
            .as_ref()
            .map(|_| std::path::PathBuf::from("<the login seed>"));
        print_dry_run(&r, &args, &name, &memory, &backend, &plan, &findings, seed);
        return Ok(());
    }

    // Step 3: pull, if the digest is not in the store. By digest, so a tag
    // that moves during the run cannot change what is booted.
    let local = match &r.local {
        Some(name) => name.clone(),
        None => {
            let store = VmImageStore::open(state_root())?;
            let local = format!("{}-{}", r.product, &r.digest[7..19]);
            super::vmimage::cmd_pull(
                &store,
                &r.pinned,
                Some(local.clone()),
                args.verify.as_deref(),
            )?;
            local
        }
    };

    // Step 4: create, through `vm create`'s own handler. Everything the
    // contract decided is passed as the flags a person would have written, so
    // there is one creation path and not two.
    match &delivery {
        None => {
            let created = super::vm::run(create_for(
                &args, &name, &local, &memory, &backend, &plan, None,
            ));
            // The mark and the login are written only on a create: a VM that
            // existed keeps what its own creation wrote, and the digest it was
            // booted from does not change because a newer one was asked for.
            if rerun_is == Rerun::Create {
                after_create(
                    created,
                    || super::vm::recorded(&at).is_some(),
                    || {
                        remember(&at, &r.product, &r.digest)?;
                        // D2: whose login it is and where the appliance keeps it.
                        match super::appliance_login::pointer(contract.login.as_deref()) {
                            Some(c) => super::appliance_login::record(&at, &c),
                            None => Ok(()),
                        }
                    },
                    || {},
                    &at,
                )?;
            } else {
                created?;
            }
        }
        // A login is planned only for a VM about to be created.
        Some(d) => create_with_login(
            &args,
            &name,
            &at,
            &local,
            &memory,
            &backend,
            &plan,
            d,
            || remember(&at, &r.product, &r.digest),
        )?,
    }

    // Step 5 (D2.5): wait for the PRODUCT, now that the guest has answered.
    // `--no-wait-ready` collapses to the P3 behaviour, and keeps the note.
    let ready_plan = match args.no_wait_ready {
        true => super::appliance_ready::Plan::Skipped,
        false => super::appliance_ready::plan(
            contract.ready.as_deref(),
            plan_port_name(&contract, &plan).zip(plan.url_port),
        ),
    };
    let ready_in = wait_for_ready(
        &ready_plan,
        super::appliance_ready::budget(contract.ready_timeout.as_deref(), args.ready_timeout),
        &at,
    )?;

    print_summary(
        &r,
        &contract,
        &at,
        &plan,
        &memory,
        &backend,
        ready_in,
        &ready_plan,
    );
    Ok(())
}

/// The contract's own NAME for the port `publish_plan` published — the first
/// declared port, which is the one it maps (A3). Returned as the contract
/// spells it so `ready` can be matched against it by name and not by number:
/// two products can serve different things on 443.
fn plan_port_name<'a>(contract: &'a Contract, plan: &Publish) -> Option<&'a str> {
    plan.url_port?;
    let ports = contract.ports.as_deref()?;
    let declared = parse_ports(ports).ok()?;
    let (name, _, _) = declared.first()?;
    // `Vec<(String, u16, String)>` is owned by this frame, so the name is
    // found again in the contract's own string to borrow from it.
    ports
        .split(',')
        .filter_map(|i| i.split_once('='))
        .map(|(n, _)| n)
        .find(|n| n == name)
}

/// What a create leaves behind. What decides is whether the VM EXISTS, not
/// whether the create returned well: it also waits for the guest, and a guest
/// that takes longer than the wait is a failure over a VM that is there and
/// already has its login. That VM is marked and its login recorded, so the same
/// command goes on from it; undoing would throw away the only copy of a
/// password the VM uses. Only a create that left no VM is undone.
fn after_create(
    created: Result<()>,
    exists: impl FnOnce() -> bool,
    keep: impl FnOnce() -> Result<()>,
    undo: impl FnOnce(),
    vm: &str,
) -> Result<()> {
    let Err(e) = created else {
        return keep();
    };
    if !exists() {
        undo();
        return Err(e);
    }
    match keep() {
        Ok(()) => super::output::info(&super::po::tf(
            "VM '{name}' is kept, with its login: run the same command again to go on waiting for it",
            &[("name", vm)],
        )),
        // The create's own error is the answer; this one is said beside it.
        Err(k) => super::output::warn(&k.to_string()),
    }
    Err(e)
}

/// Creates the VM with its login handed in (ADR-0146 D1): the secret first,
/// then the create with the seed that carries the file, then `mark` and the
/// reference on the record. A create that left no VM takes the secret with it
/// ([`after_create`]); the document, which holds the password in clear, is
/// removed whatever happens.
#[allow(clippy::too_many_arguments)]
fn create_with_login(
    args: &ApplianceArgs,
    name: &str,
    at: &str,
    local: &str,
    memory: &Option<String>,
    backend: &Option<String>,
    plan: &Publish,
    d: &super::appliance_login::Delivery,
    mark: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let keys = args
        .ssh_keys
        .iter()
        .map(|k| super::vm::resolve_ssh_key(k))
        .collect::<Result<Vec<_>>>()?;
    let doc = super::appliance_login::user_data(name, &keys, d)?;
    super::appliance_login::keep(d, at)?;
    let created = super::appliance_login::write_user_data(at, &doc).and_then(|seed| {
        let out = super::vm::run(create_for(
            args,
            name,
            local,
            memory,
            backend,
            plan,
            Some(seed.clone()),
        ));
        let _ = std::fs::remove_file(&seed);
        out
    });
    after_create(
        created,
        || super::vm::recorded(at).is_some(),
        || {
            mark()?;
            super::appliance_login::record(at, &super::appliance_login::credentials(d))
        },
        || super::appliance_login::forget(d),
        at,
    )
}

/// The `appliance` annotation an existing VM carries, `None` when there is no
/// VM of that name.
fn recorded_appliance(vm: &str) -> Option<String> {
    // A VM of this name that is NOT an appliance still owns the name: the empty
    // mark is what the re-run rules refuse it by.
    super::vm::recorded(vm).map(|vm| vm.annotations.get(ANNOTATION).cloned().unwrap_or_default())
}

/// The same mark, from a document that carries it (`--dry-run -o yaml` writes
/// it): the VM `stack apply` makes is then the appliance the run would have
/// made, and `delonix appliance` over that name knows it instead of refusing
/// it as somebody else's VM. A document without the mark leaves the record's.
pub(crate) fn carry(
    declared: &std::collections::BTreeMap<String, String>,
    record: &mut std::collections::BTreeMap<String, String>,
) {
    if let Some(mark) = declared.get(ANNOTATION) {
        record.insert(ANNOTATION.to_string(), mark.clone());
    }
}

/// Writes `<product>@<digest>` on the record (D1), so `vm describe` shows what
/// the VM was booted from and a re-run can be judged.
fn remember(vm: &str, product: &str, digest: &str) -> Result<()> {
    super::vm::annotate(vm, |a| {
        a.insert(ANNOTATION.to_string(), format!("{product}@{digest}"));
    })
}

/// What this run publishes (A3), and the host port the URL is built on.
///
/// `--publish` given: exactly those, and the URL is left to the guest's own
/// address — a person who chose the mapping knows it better than this does.
/// `--no-publish`: nothing. Otherwise the UI port, on loopback.
fn publish_for(args: &ApplianceArgs, ports: Option<&str>, vm: &str) -> Result<Publish> {
    if args.no_publish {
        return Ok(Publish {
            specs: Vec::new(),
            left: ports
                .map(|p| parse_ports(p).unwrap_or_default())
                .unwrap_or_default()
                .into_iter()
                .map(|(n, p, _)| (n, p))
                .collect(),
            url_port: None,
        });
    }
    if !args.publish.is_empty() {
        return Ok(Publish {
            specs: args.publish.clone(),
            left: Vec::new(),
            url_port: None,
        });
    }
    if let Some(recorded) = ports_of_existing(args, vm)? {
        return Ok(published_already(ports, &recorded));
    }
    let Some(ports) = ports else {
        return Ok(Publish {
            specs: Vec::new(),
            left: Vec::new(),
            url_port: None,
        });
    };
    let base = state_root();
    // "Free" is every holder `vm create` itself would refuse for: another VM,
    // a container, or a host process. Asked HERE so a held port costs no
    // download, and asked through the same code that will enforce it, so the
    // answer cannot differ between the preflight and the create.
    let free = |p: u16| -> bool {
        super::vm_publish::resolve(
            &base,
            super::vm_publish::Asked::Flag(vm),
            args.namespace.as_deref().unwrap_or("default"),
            &[format!("127.0.0.1:{p}:{p}")],
        )
        .is_ok()
    };
    Ok(publish_plan(ports, &free))
}

/// The ports the VM of this name publishes, `None` when there is no such VM.
/// One that is up answers on what it was booted with; one that is not will be
/// started by this run, with what its next boot publishes.
fn ports_of_existing(args: &ApplianceArgs, vm: &str) -> Result<Option<Vec<String>>> {
    use delonix_model::records::Status;
    let ns = args.namespace.as_deref().unwrap_or("default");
    Ok(delonix_vm::list(&state_root())?
        .into_iter()
        .find(|v| v.name == vm && super::vm::vm_ns(v) == ns)
        .map(|v| match v.status {
            Status::Running | Status::Paused => v.boot.published_ports,
            _ => v.next_published_ports().to_vec(),
        }))
}

/// The `vm create` this run amounts to. One place builds it, so `--dry-run`
/// cannot print a line that differs from the one that runs.
pub(crate) fn create_for(
    args: &ApplianceArgs,
    name: &str,
    disk: &str,
    memory: &Option<String>,
    backend: &Option<String>,
    plan: &Publish,
    user_data: Option<std::path::PathBuf>,
) -> super::vm::VmCmd {
    super::vm::VmCmd::Create {
        name: name.to_string(),
        url_img: None,
        disk: Some(disk.to_string()),
        distro: None,
        vcpus: args.vcpus,
        memory: memory.clone(),
        network: args.network.clone(),
        namespace: args.namespace.clone(),
        kernel: None,
        initrd: None,
        firmware: None,
        cmdline: None,
        seed: None,
        hostname: None,
        ssh_keys: args.ssh_keys.clone(),
        user_data,
        restart_policy: None,
        hugepages: false,
        cpu_affinity: None,
        devices: Vec::new(),
        backend: backend.clone(),
        require: Vec::new(),
        net_mode: args.net_mode.clone(),
        bridge: args.bridge.clone(),
        ip: args.ip.clone(),
        allow_mac_spoofing: false,
        allow_source: Vec::new(),
        publish: plan.specs.clone(),
        vnc: false,
        console: false,
        disk_size_gib: args.disk_size_gib,
        vcpus_max: None,
        memory_max: None,
        // The GUEST is waited for, and the summary says that is all that was
        // waited for. Waiting for the PRODUCT is phase P4.
        wait: true,
        boot_timeout: args.boot_timeout,
        rm: args.rm,
        rm_after: None,
        capture_serial: false,
    }
}

/// The `vm create` line, as a person would type it — built from the same
/// struct the run uses, by listing the flags that are actually set.
fn create_line(c: &super::vm::VmCmd) -> String {
    let super::vm::VmCmd::Create {
        name,
        disk,
        vcpus,
        memory,
        backend,
        publish,
        boot_timeout,
        user_data,
        ..
    } = c
    else {
        return String::new();
    };
    let mut out = format!("delonix vm create {name}");
    if let Some(d) = disk {
        out.push_str(&format!(" --disk {d}"));
    }
    if let Some(v) = vcpus {
        out.push_str(&format!(" --vcpus {v}"));
    }
    if let Some(m) = memory {
        out.push_str(&format!(" --memory {m}"));
    }
    if let Some(b) = backend {
        out.push_str(&format!(" --backend {b}"));
    }
    for p in publish {
        out.push_str(&format!(" --publish {p}"));
    }
    if let Some(u) = user_data {
        out.push_str(&format!(" --user-data {}", u.display()));
    }
    out.push_str(&format!(" --wait --boot-timeout {boot_timeout}"));
    out
}

/// `--dry-run` (D3): the resolved digest, the preflight's numbers, and the
/// `vm create` the run would amount to. Pulls nothing, creates nothing.
#[allow(clippy::too_many_arguments)]
fn print_dry_run(
    r: &Resolved,
    args: &ApplianceArgs,
    name: &str,
    memory: &Option<String>,
    backend: &Option<String>,
    plan: &Publish,
    findings: &[Finding],
    seed: Option<std::path::PathBuf>,
) {
    println!("{}", r.pinned);
    match r.download {
        Some(bytes) => println!(
            "{}",
            super::po::tf("download  {size}", &[("size", &fmt_size(bytes))])
        ),
        None => println!(
            "{}",
            super::po::t("download  nothing: this digest is already in the store")
        ),
    }
    let host = host_now(&state_root());
    if let Some(free) = host.store_free {
        println!(
            "{}",
            super::po::tf("store     {free} free", &[("free", &fmt_size(free))])
        );
    }
    if let Some(avail) = host.mem_available {
        println!(
            "{}",
            super::po::tf(
                "memory    {avail} available",
                &[("avail", &fmt_size(avail))]
            )
        );
    }
    for f in findings {
        match f {
            Finding::Refuse(why) => {
                println!("{} {}", super::po::t("refused:"), super::po::t_dyn(why))
            }
            Finding::Warn(why) => {
                println!("{} {}", super::po::t("warning:"), super::po::t_dyn(why))
            }
        }
    }
    println!();
    println!(
        "{}",
        create_line(&create_for(
            args,
            name,
            r.local.as_deref().unwrap_or("<the pulled image>"),
            memory,
            backend,
            plan,
            seed,
        ))
    );
}

/// `--dry-run -o yaml` (A4): the document this run is equal to on stdout, and
/// what a document cannot carry on stderr AND at its head.
#[allow(clippy::too_many_arguments)]
fn print_document(
    r: &Resolved,
    contract: &Contract,
    args: &ApplianceArgs,
    name: &str,
    memory: &Option<String>,
    backend: &Option<String>,
    plan: &Publish,
) -> Result<()> {
    use super::appliance_document::Disk;
    let mut notes = Vec::new();
    let login = contract.login.as_deref();
    if let Some(super::appliance_login::Source::File(_)) = login
        .and_then(super::appliance_login::parse)
        .map(|l| l.source)
    {
        notes.push(super::po::tf(
            "the admin password is not in this document: `delonix appliance` makes one and hands it in, and a VM made from the document makes its own on its first boot, kept inside the guest",
            &[],
        ));
    }
    let disk = match r.offline {
        false => Disk::Pull(&r.pinned),
        true => {
            notes.push(super::po::tf(
                "the registry did not answer: `disk:` names the image in this node's store, and another node does not have it",
                &[],
            ));
            Disk::Store(&r.pinned)
        }
    };
    let create = create_for(args, name, &r.pinned, memory, backend, plan, None);
    let text = super::appliance_document::render(
        &create,
        &format!("{}@{}", r.product, r.digest),
        disk,
        super::appliance_login::pointer(login).as_ref(),
        &notes,
    )?;
    for n in &notes {
        super::output::warn(n);
    }
    print!("{text}");
    Ok(())
}

/// The summary (D2.6). Every line is a fact this run measured.
#[allow(clippy::too_many_arguments)]
fn print_summary(
    r: &Resolved,
    contract: &Contract,
    name: &str,
    plan: &Publish,
    memory: &Option<String>,
    backend: &Option<String>,
    ready_in: Option<std::time::Duration>,
    ready_plan: &super::appliance_ready::Plan,
) {
    let version = contract.version.clone().unwrap_or_default();
    println!(
        "{} {} {}",
        r.product,
        version,
        match r.download {
            Some(bytes) => super::po::tf("{size} pulled", &[("size", &fmt_size(bytes))]),
            None => super::po::t("already in the store").to_string(),
        }
    );
    if r.offline {
        println!(
            "{}",
            super::po::t(
                "the registry could not be reached: this is the build the store already held"
            )
        );
    }
    let shape = [
        backend.clone(),
        Some(format!("{} vCPU", r.image.default_vcpus.unwrap_or(1))),
        memory.clone(),
        // The time belongs to the shape line (D2.6's example) and only when
        // there IS one: a run that did not wait for the product says nothing
        // about how long the product took.
        ready_in.map(|d| {
            super::po::tf(
                "ready in {time}",
                &[("time", &super::output::fmt_elapsed(d))],
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    println!("{name}   {shape}");
    println!();
    for line in summary_lines(&Measured {
        url: plan
            .url_port
            .and_then(|p| url_for(contract.ready.as_deref(), p)),
        guest_ip: guest_address(name),
        login: contract
            .login
            .as_deref()
            .and_then(|l| login_line(l, super::appliance_login::recorded(name).as_ref(), name)),
        vm: name.to_string(),
        left: plan.left.clone(),
        declares_ready: contract.ready.is_some(),
        product_unchecked: ready_in.is_none(),
        unprovable: match ready_plan {
            super::appliance_ready::Plan::Unprovable { why, .. } => Some(*why),
            _ => None,
        },
    }) {
        println!("{line}");
    }
}

/// Waits for the product's own `ready` check (D2.5), and returns how long it
/// took. `Ok(None)` means the wait was not run at all — the caller turns that
/// into the summary's note, with the reason it already holds.
///
/// A deadline that passes is DX-8503 and exit 124, exactly as `vm create
/// --wait` does, and the VM is LEFT RUNNING: the usual reason to get here is a
/// timeout that was too short for this host, and destroying the VM would throw
/// away the one thing the person needs to look at. The message says so, and
/// names the console.
fn wait_for_ready(
    plan: &super::appliance_ready::Plan,
    budget: std::time::Duration,
    vm: &str,
) -> Result<Option<std::time::Duration>> {
    use super::appliance_ready as ready;
    let ready::Plan::Ask { url, port } = plan else {
        return Ok(None);
    };
    // One client for the whole wait, so TLS is set up once. `danger_accept_
    // invalid_certs`: an appliance on its first boot serves a certificate it
    // generated for itself, and this check asks "does the product answer",
    // never "is this certificate trusted" — the same decision the OPNsense,
    // Proxmox and TrueNAS providers already make, and the connection is to
    // 127.0.0.1 through a forwarder this run created. `local_http` keeps it off
    // the environment's proxy, which cannot reach that address.
    let client = super::util::local_http()
        .danger_accept_invalid_certs(true)
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::Runtime {
            context: "ready check client",
            message: e.to_string(),
        })?;
    let start = std::time::Instant::now();
    let deadline = start + budget;
    let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let tty = super::output::color_enabled();
    let mut i = 0usize;
    let mut run = 0u32;
    loop {
        let answered = client
            .get(url)
            .send()
            .map(|r| ready::answered(r.status().as_u16()))
            .unwrap_or(false);
        run = ready::tally(run, answered);
        if ready::settled(run) {
            if tty {
                eprint!("\r\x1b[K");
            }
            return Ok(Some(start.elapsed()));
        }
        if std::time::Instant::now() >= deadline {
            if tty {
                eprint!("\r\x1b[K");
            }
            // The two timeouts read differently on purpose. "Never answered"
            // and "answered and would not hold" send a person to different
            // places: the first to the boot, the second to the service's own
            // log, and telling them apart is the whole reason the run is
            // counted rather than the answers totalled.
            let why = match run {
                0 => super::po::tf(
                    "vm '{vm}' is running, but {url} never answered within the ready timeout — `delonix vm console {vm}` to watch the first boot",
                    &[("vm", vm), ("url", url)],
                ),
                _ => super::po::tf(
                    "vm '{vm}' is running and {url} answered, but not steadily enough to call ready — the product is still starting; `delonix vm console {vm}` to watch it",
                    &[("vm", vm), ("url", url)],
                ),
            };
            return Err(Error::coded(8503, Error::Timeout(why)));
        }
        // The gap is slept in slices so the spinner keeps turning: the probe
        // cadence is the contract's, the frame rate is the reader's, and
        // tying them together would leave a still spinner for two seconds at
        // a time.
        let until = std::time::Instant::now() + ready::STABLE_GAP;
        while std::time::Instant::now() < until {
            if tty {
                eprint!(
                    "\r\x1b[K{} {}",
                    frames[i % 10],
                    super::po::tf(
                        "waiting for {port} on '{vm}'...",
                        &[("port", port), ("vm", vm)]
                    )
                );
                use std::io::Write;
                let _ = std::io::stderr().flush();
            }
            i += 1;
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

/// The guest's own address, read from the record this run just wrote.
fn guest_address(name: &str) -> Option<String> {
    super::vm::recorded(name)?.ip
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The eleven tags ADR-0147 D4 left in the appliance repository, measured
    /// on 2026-12-16 and listed in that ADR's own table. The four `proxmox-`
    /// products are what makes this list the right fixture: a resolver that
    /// matches on a prefix picks one of them for a name no product has.
    fn published() -> Vec<String> {
        [
            "carbonio-26.9.0",
            "glpi-11.0.9",
            "monitoring-7.0",
            "openstack-2026.1",
            "opnsense-26.1.2",
            "proxmox-backup-server-4.2",
            "proxmox-datacenter-manager-1.1",
            "proxmox-mail-gateway-9.1",
            "proxmox-ve-9.2",
            "truenas-scale-25.10.5",
            "wazuh-4.14.11",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn one_word_names_the_product_s_only_tag() {
        assert_eq!(
            pick_tag(&published(), "glpi", None),
            Pick::One("glpi-11.0.9".into())
        );
        assert_eq!(
            pick_tag(&published(), "truenas-scale", None),
            Pick::One("truenas-scale-25.10.5".into())
        );
    }

    /// The four products sharing the `proxmox-` prefix are the reason
    /// `version_of` exists: `proxmox` is not a product, and a prefix match
    /// would have answered with one of its four neighbours.
    #[test]
    fn a_prefix_that_names_no_product_resolves_to_nothing() {
        let Pick::NoSuchProduct(have) = pick_tag(&published(), "proxmox", None) else {
            panic!("a shared prefix must not resolve to one of the products that share it");
        };
        assert!(have.contains(&"proxmox-ve".to_string()));
        assert!(have.contains(&"proxmox-backup-server".to_string()));
        // And the longer name still resolves, which is what makes the refusal
        // above a distinction and not a blanket failure.
        assert_eq!(
            pick_tag(&published(), "proxmox-ve", None),
            Pick::One("proxmox-ve-9.2".into())
        );
    }

    #[test]
    fn a_version_that_is_not_published_names_the_one_that_is() {
        assert_eq!(
            pick_tag(&published(), "glpi", Some("11.0.9")),
            Pick::One("glpi-11.0.9".into())
        );
        assert_eq!(
            pick_tag(&published(), "glpi", Some("10.0.0")),
            Pick::NoSuchVersion {
                have: vec!["glpi-11.0.9".into()]
            }
        );
    }

    /// ADR-0147 D2 is one tag per product. A repository that broke it is
    /// REPORTED, not guessed at: picking the "newest" of two would boot a
    /// build nobody named.
    #[test]
    fn two_tags_for_one_product_are_reported_not_guessed() {
        let tags = vec!["glpi-11.0.9".to_string(), "glpi-11.0.10".to_string()];
        let Pick::Several(found) = pick_tag(&tags, "glpi", None) else {
            panic!("two builds of one product must not resolve to one of them");
        };
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn the_products_listed_are_the_eleven_that_are_published() {
        let products = products_in(&published());
        assert_eq!(products.len(), 11, "got {products:?}");
        assert!(products.contains(&"proxmox-datacenter-manager".to_string()));
        assert!(!products.contains(&"proxmox".to_string()));
    }

    #[test]
    fn what_image_is_taken_apart_into() {
        assert_eq!(
            asked_for("glpi").unwrap(),
            Asked::Product {
                product: "glpi".into(),
                version: None
            }
        );
        assert_eq!(
            asked_for("glpi:11.0.9").unwrap(),
            Asked::Product {
                product: "glpi".into(),
                version: Some("11.0.9".into())
            }
        );
        let full = "ghcr.io/me/mine:v1";
        assert_eq!(asked_for(full).unwrap(), Asked::Reference(full.into()));
        let d = format!("glpi@sha256:{}", "a".repeat(64));
        assert_eq!(
            asked_for(&d).unwrap(),
            Asked::Digest {
                product: "glpi".into(),
                digest: format!("sha256:{}", "a".repeat(64))
            }
        );
        // A digest that is not one is refused rather than sent to a registry.
        assert!(asked_for("glpi@sha256:short").is_err());
        assert!(asked_for(&format!("glpi@sha256:{}", "z".repeat(64))).is_err());
    }

    /// The refusal this phase exists for: a 10 GiB download is never the way a
    /// person learns that it does not fit (D2.2).
    #[test]
    fn a_store_without_room_is_refused_and_both_numbers_are_named() {
        let host = Host {
            store_free: Some(500 * 1024 * 1024),
            mem_available: Some(16 * 1024 * 1024 * 1024),
        };
        let found = preflight(&host, Some(2 * 1024 * 1024 * 1024), None, None, None);
        let [Finding::Refuse(why)] = found.as_slice() else {
            panic!("a store with 500 MiB free must refuse a 2 GiB download, got {found:?}");
        };
        assert!(why.contains("500.0 MiB"), "{why}");
        assert!(why.contains("2.00 GiB"), "{why}");
    }

    /// The same store, the same numbers, and the image already pulled: there
    /// is no download to refuse, so there is no refusal.
    #[test]
    fn nothing_is_refused_for_a_download_that_will_not_happen() {
        let host = Host {
            store_free: Some(500 * 1024 * 1024),
            mem_available: Some(16 * 1024 * 1024 * 1024),
        };
        assert_eq!(preflight(&host, None, None, None, None), Vec::new());
    }

    /// A host that cannot be measured is not a host that is full. Judging it
    /// would make a pull fail on a filesystem `statvfs` happens not to answer
    /// for.
    #[test]
    fn a_number_the_host_does_not_give_decides_nothing() {
        let blind = Host {
            store_free: None,
            mem_available: None,
        };
        assert_eq!(
            preflight(&blind, Some(u64::MAX), Some(u64::MAX), None, None),
            Vec::new()
        );
    }

    #[test]
    fn too_little_memory_warns_and_does_not_refuse() {
        let host = Host {
            store_free: Some(100 * 1024 * 1024 * 1024),
            mem_available: Some(1024 * 1024 * 1024),
        };
        let found = preflight(&host, Some(1024), Some(4 * 1024 * 1024 * 1024), None, None);
        let [Finding::Warn(why)] = found.as_slice() else {
            panic!("memory is a warning, not a refusal, got {found:?}");
        };
        assert!(
            why.contains("4.00 GiB") && why.contains("1.00 GiB"),
            "{why}"
        );
    }

    /// ADR-0145 D1, judged BEFORE the download: `vm create` makes the same
    /// decision, but only once the image is in the store.
    #[test]
    fn a_bios_image_refuses_cloud_hypervisor_before_anything_is_pulled() {
        let host = Host {
            store_free: Some(u64::MAX),
            mem_available: Some(u64::MAX),
        };
        let found = preflight(
            &host,
            Some(1024),
            None,
            Some(ImageFirmware::Bios),
            Some("cloud-hypervisor"),
        );
        let [Finding::Refuse(why)] = found.as_slice() else {
            panic!("a BIOS image on cloud-hypervisor must be refused, got {found:?}");
        };
        assert!(why.contains("BIOS") && why.contains("libvirt"), "{why}");
        // The same image, with no backend named, lands on libvirt by itself.
        assert_eq!(
            preflight(&host, Some(1024), None, Some(ImageFirmware::Bios), None),
            Vec::new()
        );
        assert_eq!(
            backend_for(Some(ImageFirmware::Bios), None),
            Some("libvirt".into())
        );
        // And a UEFI image changes nothing at all.
        assert_eq!(
            firmware_refusal(Some(ImageFirmware::Uefi), Some("cloud-hypervisor")),
            None
        );
        assert_eq!(firmware_refusal(None, Some("cloud-hypervisor")), None);
    }

    /// A3: only the UI port, on loopback. The ADR's own example prints
    /// `https://127.0.0.1:8443/` for a product that serves 443.
    #[test]
    fn only_the_ui_port_is_published_and_the_rest_are_named() {
        let free = |_: u16| true;
        let p = publish_plan("web=443/tcp,api=55000/tcp,agent=1514/tcp", &free);
        assert_eq!(p.specs, vec!["127.0.0.1:8443:443/tcp".to_string()]);
        assert_eq!(p.url_port, Some(8443));
        assert_eq!(
            p.left,
            vec![("api".to_string(), 55000), ("agent".to_string(), 1514)]
        );
    }

    /// A re-run asks where the VM answers, not where a new one would be put.
    #[test]
    fn a_vm_that_exists_is_asked_on_the_port_it_publishes() {
        let wazuh = Some("web=443/tcp,agents=1514/tcp,api=55000/tcp");
        let one = |s: &str| published_already(wazuh, &[s.to_string()]);
        let p = one("127.0.0.1:8445:443/tcp");
        assert_eq!(p.url_port, Some(8445));
        assert_eq!(p.specs, ["127.0.0.1:8445:443/tcp"]);
        assert_eq!(
            p.left,
            [("agents".to_string(), 1514), ("api".to_string(), 55000)]
        );
        // Every address includes loopback; one other address does not.
        assert_eq!(one("0.0.0.0:8445:443/tcp").url_port, Some(8445));
        assert_eq!(one("192.168.1.5:8445:443/tcp").url_port, None);
        // The UI is not published: no URL, and it is listed as left.
        let api = one("127.0.0.1:55000:55000/tcp");
        assert_eq!(api.url_port, None);
        assert_eq!(api.left[0], ("web".to_string(), 443));
        // A VM that publishes nothing keeps publishing nothing.
        let none = published_already(wazuh, &[]);
        assert_eq!(
            (none.specs.len(), none.url_port, none.left.len()),
            (0, None, 3)
        );
    }

    #[test]
    fn a_held_host_port_moves_to_a_free_one() {
        // 8443 held, 8444 free.
        let free = |p: u16| p != 8443;
        assert_eq!(host_port_for(443, &free), Some(8444));
        // An unprivileged port keeps its own number when it is free.
        assert_eq!(host_port_for(8080, &|_: u16| true), Some(8080));
        // A hundred held in a row gives up rather than looping.
        assert_eq!(host_port_for(443, &|_: u16| false), None);
    }

    /// The scheme is the contract's, never a guess: an http UI printed as
    /// https is a URL that does not open.
    #[test]
    fn the_url_s_scheme_and_path_come_from_the_ready_check() {
        assert_eq!(
            url_for(Some("https:web:/"), 8443).as_deref(),
            Some("https://127.0.0.1:8443/")
        );
        assert_eq!(
            url_for(Some("http:web:/login"), 8080).as_deref(),
            Some("http://127.0.0.1:8080/login")
        );
        // `tcp:` says nothing about a browser, and neither does no key at all.
        assert_eq!(url_for(Some("tcp:api"), 55000), None);
        assert_eq!(url_for(None, 8443), None);
    }

    /// The wait for the guest is inside the create, so a guest slower than the
    /// wait used to lose its mark AND the secret holding its password, while the
    /// VM went on booting with that password (measured on glpi, 2026-12-21).
    #[test]
    fn a_create_that_failed_over_a_vm_that_exists_keeps_its_login() {
        let run = |created: Result<()>, exists: bool| {
            let (kept, undone) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let out = after_create(
                created,
                || exists,
                || {
                    kept.set(kept.get() + 1);
                    Ok(())
                },
                || undone.set(undone.get() + 1),
                "web",
            );
            (out.is_ok(), kept.get(), undone.get())
        };
        let late = || Err(Error::Invalid("the guest did not answer in time".into()));
        assert_eq!(run(Ok(()), true), (true, 1, 0));
        assert_eq!(run(late(), true), (false, 1, 0), "the VM is there: keep it");
        assert_eq!(run(late(), false), (false, 0, 1), "no VM: nothing to keep");
    }

    #[test]
    fn a_rerun_of_the_same_name_with_another_product_is_refused() {
        let d = "sha256:aaaa";
        assert_eq!(rerun(None, "glpi", d), Rerun::Create);
        assert_eq!(rerun(Some("glpi@sha256:aaaa"), "glpi", d), Rerun::Same);
        assert_eq!(
            rerun(Some("wazuh@sha256:aaaa"), "glpi", d),
            Rerun::OtherProduct {
                was: "wazuh".into()
            }
        );
        assert_eq!(
            rerun(Some("glpi@sha256:bbbb"), "glpi", d),
            Rerun::OtherDigest {
                was: "sha256:bbbb".into()
            }
        );
        // A VM of that name that is not an appliance at all owns the name too.
        // No product to name, so it is not «another product».
        assert_eq!(rerun(Some(""), "glpi", d), Rerun::NotAnAppliance);
    }

    /// D2.6: a field with nothing to say is left OUT, not printed as `-`. A
    /// `-` in a login column reads as "there is no login", and on these images
    /// there always is one.
    #[test]
    fn a_field_with_nothing_to_say_is_left_out() {
        let bare = Measured {
            vm: "itsm".into(),
            ..Default::default()
        };
        let lines = summary_lines(&bare);
        assert!(
            !lines.iter().any(|l| l.contains(" - ")),
            "no column is filled with a dash: {lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("url")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("login")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("delonix vm console itsm")));
    }

    /// The columns line up, and they line up by WIDTH — the summary's shape in
    /// the ADR, kept by formatting rather than by runs of spaces inside the
    /// literals, which `architecture.rs` refuses (and refused this summary on
    /// its first run).
    #[test]
    fn every_summary_row_starts_its_value_in_the_same_column() {
        let m = Measured {
            vm: "itsm".into(),
            url: Some("http://127.0.0.1:8080/".into()),
            login: Some("glpi".into()),
            left: vec![("ssh".into(), 22)],
            guest_ip: None,
            declares_ready: true,
            product_unchecked: true,
            unprovable: None,
        };
        let value_at: Vec<usize> = summary_lines(&m)
            .iter()
            // The rows, not the blank line or the note.
            .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
            .map(|l| {
                let label_end = l.trim_start().find(' ').expect("a row has a label");
                2 + l.trim_start()[label_end..]
                    .find(|c: char| c != ' ')
                    .expect("a row has a value")
                    + label_end
            })
            .collect();
        assert_eq!(value_at.len(), 4, "url, login, console and the left port");
        assert!(
            value_at.iter().all(|c| *c == value_at[0]),
            "values start in different columns: {value_at:?}"
        );
    }

    /// The honesty this verb owes: when the product was NOT checked, the note
    /// says WHICH of the four reasons it was. Four separate sentences and not
    /// one with a hole in it — a person reading "not checked" can do nothing,
    /// and a person reading "this run published no host port for the port its
    /// check names" knows to pass `--publish`.
    #[test]
    fn the_summary_says_the_product_was_not_checked_and_which_case_it_is() {
        // Declared, provable, and the person asked not to wait.
        let asked_not_to = Measured {
            vm: "glpi".into(),
            url: Some("http://127.0.0.1:8080/".into()),
            declares_ready: true,
            product_unchecked: true,
            ..Default::default()
        };
        let lines = summary_lines(&asked_not_to);
        assert!(lines.iter().any(|l| l.contains("not checked")), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("--no-wait-ready")),
            "the one reason that is the person's own choice says so: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("declares no ready check")),
            "an image that DOES declare one must not be told it declares none: {lines:?}"
        );

        let silent = Measured {
            vm: "opnsense".into(),
            declares_ready: false,
            product_unchecked: true,
            ..Default::default()
        };
        assert!(
            summary_lines(&silent)
                .iter()
                .any(|l| l.contains("declares no ready check")),
            "and an image that declares none is told exactly that"
        );

        // Trap 1: the measured OPNsense case. The note must name the reason,
        // because "not checked" over a `tcp:` check invites the reader to
        // conclude the check simply has not run yet.
        let forwarded = Measured {
            vm: "fw".into(),
            declares_ready: true,
            product_unchecked: true,
            unprovable: Some(super::super::appliance_ready::Unprovable::TcpThroughForwarder),
            ..Default::default()
        };
        assert!(
            summary_lines(&forwarded)
                .iter()
                .any(|l| l.contains("tcp connect")),
            "the tcp case names itself"
        );

        let no_path = Measured {
            vm: "mon".into(),
            declares_ready: true,
            product_unchecked: true,
            unprovable: Some(super::super::appliance_ready::Unprovable::NoHostPath),
            ..Default::default()
        };
        assert!(
            summary_lines(&no_path)
                .iter()
                .any(|l| l.contains("published no host port")),
            "and so does the unpublished-port case"
        );
    }

    /// The other half: a run that DID wait says nothing at all about the
    /// product not being checked. The note is the one line P4 exists to
    /// delete, and a stale copy of it would unsay the whole phase.
    #[test]
    fn a_run_that_waited_for_the_product_prints_no_note_at_all() {
        let checked = Measured {
            vm: "itsm".into(),
            url: Some("http://127.0.0.1:8080/".into()),
            declares_ready: true,
            product_unchecked: false,
            ..Default::default()
        };
        let lines = summary_lines(&checked);
        assert!(
            !lines.iter().any(|l| l.contains("not checked")),
            "a checked product is not announced as unchecked: {lines:?}"
        );
        assert!(
            lines.last().is_some_and(|l| !l.is_empty()),
            "and no blank line is left dangling where the note used to be: {lines:?}"
        );
    }

    /// A digest already in the store is not a download — whichever of the two
    /// digests that store's record happens to carry.
    ///
    /// Measured on 2026-12-19, and it is why this test exists: the layered
    /// glpi records the MANIFEST's digest, so matching only the first layer's
    /// reported a 755.7 MiB download for an image that was already there, on
    /// every single re-run.
    #[test]
    fn an_image_already_in_the_store_is_found_by_either_digest() {
        let l = Look {
            pinned: "repo@sha256:manifest".into(),
            manifest_digest: "sha256:manifest".into(),
            disk_digest: "sha256:disk".into(),
            size: 755,
            image: VmImage::default(),
        };
        let by_manifest = VmImage {
            name: "layered".into(),
            digest: "sha256:manifest".into(),
            ..Default::default()
        };
        let by_disk = VmImage {
            name: "single-layer".into(),
            digest: "sha256:disk".into(),
            ..Default::default()
        };
        let other = VmImage {
            name: "someone-else".into(),
            digest: "sha256:unrelated".into(),
            ..Default::default()
        };
        assert_eq!(
            in_store(std::slice::from_ref(&by_manifest), &l).map(|i| i.name.as_str()),
            Some("layered")
        );
        assert_eq!(
            in_store(std::slice::from_ref(&by_disk), &l).map(|i| i.name.as_str()),
            Some("single-layer")
        );
        assert!(in_store(&[other], &l).is_none());
    }

    /// The password is never printed, only where it is (ADR-0146).
    #[test]
    fn the_login_line_says_where_the_password_is_and_never_what_it_is() {
        let file = "user=admin;password=file:/etc/delonix/admin-password";
        // Nothing recorded: the engine says it holds nothing, and does not
        // point at a path the image deletes once it has read it.
        let none = login_line(file, None, "itsm").unwrap();
        assert!(none.starts_with("admin  ("), "{none}");
        assert!(!none.contains("/etc/delonix"), "{none}");
        assert_eq!(login_line("admin:secret", None, "x"), None);
    }

    /// D3 (ADR-0146 L-c): a login every copy of the image shares carries
    /// ADR-0048's `(vendor default — change it)` in the place a password would
    /// stand — the user, two spaces, then the flag, and nothing after it — and
    /// never the default itself. Checked by position: a line that said "not a
    /// vendor default — change it" somewhere would hold the substring too.
    #[test]
    fn a_build_default_login_is_flagged_where_the_password_would_stand() {
        for (login, user, value) in [
            (
                "user=root;password=build-default:opnsense",
                "root",
                "opnsense",
            ),
            (
                "user=root@pam;password=build-default:unknown",
                "root@pam",
                "unknown",
            ),
        ] {
            let line = login_line(login, None, "fw").unwrap();
            assert_eq!(
                line.strip_prefix(user)
                    .and_then(|rest| rest.strip_prefix("  "))
                    .and_then(|rest| rest.strip_suffix("(vendor default — change it)")),
                Some(""),
                "{line}"
            );
            assert!(
                !line.contains(value),
                "a build default is never shown: {line}"
            );
        }
    }

    /// D1 handed a password in: the line names the user, then the secret, then
    /// the command that prints it — in that order, by position (ADR-0144 D2.6's
    /// example line).
    #[test]
    fn a_login_handed_in_points_at_its_secret_and_the_command_that_reveals_it() {
        use delonix_compute::credentials::{CredentialsSpec, SecretKeyRef};
        let rec = CredentialsSpec {
            user: Some("glpi".into()),
            password: Some(SecretKeyRef {
                secret: "itsm-admin".into(),
                key: "password".into(),
            }),
            note: None,
        };
        let line = login_line(
            "user=glpi;password=file:/etc/delonix/admin-password",
            Some(&rec),
            "itsm",
        )
        .unwrap();
        let at = |needle: &str| {
            line.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {line}"))
        };
        assert!(line.starts_with("glpi  "), "{line}");
        assert!(
            at("(secret itsm-admin)") < at("delonix vm ls --credentials --reveal"),
            "{line}"
        );
        assert!(
            line.ends_with("delonix vm ls --credentials --reveal"),
            "{line}"
        );
    }

    /// D2 (ADR-0146 L-b): the appliance made the password, so the line names
    /// the user, then where it is, then the command that prints it — that
    /// order, by position, and the command for THIS VM. The record's note
    /// (no password) changes nothing: there is no secret to point at.
    #[test]
    fn a_login_the_appliance_made_points_at_the_command_that_prints_it() {
        use delonix_compute::credentials::CredentialsSpec;
        let login = "user=admin;password=generated:/root/wazuh-passwords.txt";
        let rec = CredentialsSpec {
            user: Some("admin".into()),
            password: None,
            note: Some("on the VM: /root/wazuh-passwords.txt".into()),
        };
        for recorded in [None, Some(&rec)] {
            let line = login_line(login, recorded, "siem").unwrap();
            let at = |needle: &str| {
                line.find(needle)
                    .unwrap_or_else(|| panic!("{needle}: {line}"))
            };
            assert!(line.starts_with("admin  ("), "{line}");
            assert!(
                at("/root/wazuh-passwords.txt)") < at("  delonix vm ssh"),
                "{line}"
            );
            assert!(
                line.ends_with("  delonix vm ssh siem -- sudo cat /root/wazuh-passwords.txt"),
                "{line}"
            );
            assert!(!line.contains("--reveal"), "{line}");
        }
    }
}
