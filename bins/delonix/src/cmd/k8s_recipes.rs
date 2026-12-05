//! Shared catalogue of the "recipes" for preparing a host for
//! `kubeadm`/`kubelet`/`kubectl` — the technically sensitive part (signed
//! apt repository, the right packages, swap, kernel modules, sysctls) that MUST
//! stay identical between `cmd::vmimage::build` (applies them offline, once,
//! via `virt-customize`, in the golden image) and `cmd::cluster::apply` (applies them
//! live, over SSH, on arbitrary hosts) — never diverges between the two
//! pipelines. The account (`delonix` user/root password) and installation of the
//! `delonix-cri` binary stay OUT of here, deliberately: they use different native
//! mechanisms per transport (virt-customize's `--root-password` flags
//! vs `chpasswd` over SSH; `--copy-in` vs `scp`) — forcing a common
//! shell-command there would bring no real benefit, only risk.

/// An idempotent recipe: `check` (shell command; exit code 0 = already
/// satisfied) + `apply` (shell command that satisfies it). `cmd::cluster::apply`
/// uses `check`+`apply` over SSH on LIVE hosts; `cmd::vmimage::build` uses
/// `apply_offline()` — the variant with no live effects (`modprobe`/`sysctl
/// --system`/`swapoff` make no sense in the virt-customize chroot, whose
/// kernel is the build HOST's: only persistence in /etc matters, the
/// effects happen on the VM's first boot).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HostRecipe {
    pub name: &'static str,
    pub check: String,
    pub apply: String,
    /// Variant for offline image customization (None = same as `apply`).
    pub offline: Option<String>,
}

impl HostRecipe {
    /// The command to use in an image build (offline): persistence only.
    pub fn apply_offline(&self) -> &str {
        self.offline.as_deref().unwrap_or(&self.apply)
    }
}

/// Resolves "what version did the caller ask for" into a CONCRETE number —
/// the ONE place where "the caller did not choose" becomes
/// [`vmimage::DEFAULT_K8S_VERSION`].
///
/// BUG FOUND (2026-10-15, by reading the assembled `virt-customize` command
/// line of a live `delonix vm image build -t k8s-golden`): this fallback used
/// to be an INDEPENDENT hardcoded `stable:/v1.31` inside `k8s_repo_version`,
/// while `DEFAULT_K8S_VERSION` had already moved to 1.36. A build with no
/// `--k8s-version` therefore ran
/// `curl -fsSL https://pkgs.k8s.io/core:/stable:/v1.31/deb/Release.key` —
/// four minor versions older than the documented default, and
/// `DEFAULT_K8S_VERSION` was dead code on that path. Two independent defaults
/// for one number always drift, so there is now exactly one: this function.
/// [`k8s_repo_version`] below CANNOT default anymore (it takes a concrete
/// `&str`), which is what stops the drift from coming back.
///
/// `"stable"` is the historical "newest in the channel" sentinel. No entry
/// point can reach it today — `cluster::valid_version` allows only digits and
/// dots, so it rejects the word on both the `--k8s-version` and the
/// `spec.k8sVersion` paths — so it resolves to the default as well, rather
/// than leaving the version unpinned.
pub(crate) fn resolve_k8s_version(k8s_version: Option<&str>) -> String {
    match k8s_version {
        Some(v) if v != "stable" => v.to_string(),
        _ => super::vmimage::DEFAULT_K8S_VERSION.to_string(),
    }
}

/// The `pkgs.k8s.io` repository path for a CONCRETE version: `"1.36"` →
/// `"stable:/v1.36"`.
///
/// Takes `&str` and not `Option<&str>` ON PURPOSE: the caller resolves with
/// [`resolve_k8s_version`] first, so this function has no default of its own
/// to drift away from `DEFAULT_K8S_VERSION` — see that function for the build
/// this exact divergence shipped.
///
/// BUG FOUND: `cluster.rs::valid_version` explicitly accepts (and its own
/// doc-comment/tests assert) a PATCH version like `1.31.2` — but
/// `pkgs.k8s.io` only ever publishes MINOR-level repo directories
/// (`stable:/v1.31/deb/`, never `.../v1.31.2/deb/`). A `spec.k8sVersion:
/// "1.31.2"` passed `valid_version` and produced a 404 repo URL, failing
/// `apt-get update` on every host of the cluster during `prepare_host` —
/// well after the manifest was accepted as valid. Truncate to major.minor
/// for the REPO path only; `--kubernetes-version` (kubeadm's own flag,
/// built elsewhere) still gets the full version, which is correct there.
pub(crate) fn k8s_repo_version(k8s_version: &str) -> String {
    format!("stable:/v{}", major_minor(k8s_version))
}

/// `"1.31.2"` → `"1.31"`; `"1.31"` → `"1.31"` unchanged (no third
/// component to drop). Pure, tested against the exact repo-404 scenario.
///
/// `pub(crate)` because three other decisions are made at MINOR level and must
/// use this one truncation rather than each writing its own: the repo path
/// (below), `cluster::bump_k8s_packages` (which repo a minor UPGRADE has to
/// move the host to) and `cluster::check_requested_version_installed` (whether
/// the kubeadm on the node is the one the manifest asked for).
pub(crate) fn major_minor(v: &str) -> &str {
    match v.match_indices('.').nth(1) {
        Some((idx, _)) => &v[..idx],
        None => v,
    }
}

/// The `pkgs.k8s.io` repository recipe for ONE concrete version.
///
/// Its own function, and `pub(crate)`, for [`crate::cmd::cluster`]'s upgrade
/// path: the documented procedure for crossing a MINOR version is to point
/// `/etc/apt/sources.list.d/kubernetes.list` at the new minor
/// (`pkgs.k8s.io/core:/stable:/v1.38/deb/`), and the only honest way to do
/// that is to run THIS recipe for the target version rather than to write a
/// second `echo 'deb …'` somewhere else that would drift from this one.
///
/// **Two bugs fixed here at once, both found 2026-12-05.**
///
/// 1. The check was `test -f /etc/apt/sources.list.d/kubernetes.list` — true
///    for a repo configured for ANY minor. A node whose golden shipped the
///    1.37 repo kept it when the manifest asked for 1.35, and
///    `cluster::bump_k8s_packages`, which reused "the repo already
///    configured", then ran `apt-get install kubeadm=1.38.0-*` against an
///    index that has no such package. Every minor upgrade failed on every
///    host. The check now names the minor it wants.
/// 2. `gpg --dearmor -o` REFUSES to overwrite an existing file, and
///    `/etc/apt/keyrings` does not exist before Debian 12 / Ubuntu 22.04. With
///    the check above now able to fail on a node that already has a keyring —
///    which is the whole point of making it version-aware — the apply had to
///    stop being a one-shot: `--yes` and a `mkdir -p -m 755` (the mode the
///    upstream instructions give). Without them this function's own fix would
///    have turned a silent wrong version into a hard failure at the `gpg`
///    step, which is worse, not better.
///
/// The prerequisite packages the upstream instructions install first
/// (`apt-transport-https ca-certificates curl gpg`) are deliberately NOT added
/// here: that needs an `apt-get update` of its own and belongs with the rest
/// of that gap, not smuggled into a version fix.
pub(crate) fn k8s_repo_recipe(k8s_version: &str) -> HostRecipe {
    let repo = k8s_repo_version(k8s_version);
    HostRecipe {
        // `-F` and the full `core:/stable:/vX.Y/deb/` fragment, so `v1.3` can
        // never match `v1.37` and the dots are not read as a regex.
        check: format!(
            "grep -qF 'core:/{repo}/deb/' /etc/apt/sources.list.d/kubernetes.list 2>/dev/null"
        ),
        name: "pkgs.k8s.io repository configured",
        apply: format!(
            "mkdir -p -m 755 /etc/apt/keyrings && \
             curl -fsSL https://pkgs.k8s.io/core:/{repo}/deb/Release.key | \
             gpg --dearmor --yes -o /etc/apt/keyrings/kubernetes-apt-keyring.gpg && \
             echo 'deb [signed-by=/etc/apt/keyrings/kubernetes-apt-keyring.gpg] \
             https://pkgs.k8s.io/core:/{repo}/deb/ /' > /etc/apt/sources.list.d/kubernetes.list"
        ),
        offline: None,
    }
}

/// Builds the catalogue — `extra_packages` extends the list of packages
/// installed in the `kubeadm/kubelet/kubectl` recipe without touching this function
/// (it is the "100% parameterized" part of the pipeline).
/// `k8s_version` is CONCRETE (already through [`resolve_k8s_version`]) — the
/// catalogue never decides the version by omission.
pub(crate) fn k8s_host_recipes(k8s_version: &str, extra_packages: &[String]) -> Vec<HostRecipe> {
    let mut packages = vec![
        "kubeadm".to_string(),
        "kubelet".to_string(),
        "kubectl".to_string(),
    ];
    packages.extend(extra_packages.iter().cloned());
    let packages_str = packages.join(" ");

    let mut all = vec![
        k8s_repo_recipe(k8s_version),
        HostRecipe {
            name: "kubeadm/kubelet/kubectl installed and held",
            // The check has to name the VERSION, not just the binary.
            //
            // BUG FOUND (2026-12-05): it was `command -v kubeadm`, which
            // passes on every node built from a golden image — the golden
            // installs kubeadm as its whole purpose. So on any such node this
            // recipe was skipped no matter WHICH version the manifest asked
            // for, and a `spec.k8sVersion: "1.35"` produced a cluster running
            // whatever the golden had baked in. The field was accepted,
            // validated, truncated correctly for the repo path above, and then
            // silently dropped.
            //
            // `kubeadm version -o short` prints `v1.37.1`; the minor is what
            // has to agree, because the apt repo above only exists at minor
            // level and a patch is whatever that repo currently publishes.
            // A node that still disagrees after this recipe has run is refused
            // BY NAME in `cluster::prepare_host` — the honest half, for the
            // cases this recipe cannot fix (held packages, a repo the node
            // cannot reach).
            check: format!(
                "kubeadm version -o short 2>/dev/null | grep -q '^v{}\\.'",
                major_minor(k8s_version)
            ),
            apply: format!(
                "apt-get update && apt-get install -y {packages_str} && apt-mark hold kubeadm kubelet kubectl"
            ),
            offline: None,
        },
    ];
    all.extend(k8s_config_recipes());
    all
}

/// The recipes that do NOT need network — only persistence in `/etc` (swap,
/// kernel modules, sysctls). They are the subset that the golden image's **offline**
/// build reuses as-is (`cmd::vmimage`, `--offline`): there, the apt
/// repository and the `apt-get install` are replaced by `.deb`s already downloaded and
/// VERIFIED on the host + `dpkg -i`, so the `virt-customize` appliance can
/// run with `--no-network`. `k8s_host_recipes` = the 2 network ones + these, so
/// `cluster apply` (live hosts) keeps seeing the full catalogue.
pub(crate) fn k8s_config_recipes() -> Vec<HostRecipe> {
    let mut all = vec![
        HostRecipe {
            name: "swap disabled",
            check: "! swapon --show | grep -q .".to_string(),
            apply: "swapoff -a && sed -i '/[[:space:]]swap[[:space:]]/d' /etc/fstab".to_string(),
            offline: Some("sed -i '/[[:space:]]swap[[:space:]]/d' /etc/fstab".to_string()),
        },
        HostRecipe {
            name: "overlay/br_netfilter kernel modules loaded",
            // The check has to ask BOTH halves of what the apply does —
            // PERSIST the list and LOAD the modules — because `prepare_host`
            // skips the apply entirely when it passes.
            //
            // BUG FOUND (2026-12-05, reading this against the kubeadm node
            // prerequisites): it used to ask only `lsmod`. Anything else that
            // had already loaded these — Docker loads both — made the check
            // pass on a host where `/etc/modules-load.d/k8s.conf` did not
            // exist, so the apply never ran and NOTHING was persisted. The
            // node worked until its next reboot and then came up without the
            // two modules the kubelet and every CNI need. A check that is
            // weaker than its own apply is not an idempotency check; it is a
            // way to skip work that was never done.
            //
            // `-d /sys/module/<m>` as the second half of each test, for the
            // reason `cni_prereq_recipes` already states for itself: a module
            // built INTO the kernel is never listed by `lsmod`, and reading
            // only `lsmod` would re-run this recipe forever on such a kernel.
            // That reasoning was written one recipe below and not applied
            // here.
            check: "test -f /etc/modules-load.d/k8s.conf && \
                    (lsmod | grep -q '^overlay' || test -d /sys/module/overlay) && \
                    (lsmod | grep -q '^br_netfilter' || test -d /sys/module/br_netfilter)"
                .to_string(),
            apply: "printf 'overlay\\nbr_netfilter\\n' > /etc/modules-load.d/k8s.conf && \
                    modprobe overlay && modprobe br_netfilter"
                .to_string(),
            offline: Some(
                "printf 'overlay\\nbr_netfilter\\n' > /etc/modules-load.d/k8s.conf".to_string(),
            ),
        },
        HostRecipe {
            name: "kubelet/CNI network sysctls applied",
            // Same class of bug as the recipe above, and the same fix: the
            // check has to cover the apply, which writes a FILE and then
            // applies it.
            //
            // BUG FOUND (2026-12-05): it used to read `net.ipv4.ip_forward`
            // alone — one of the three values the apply writes. On any host
            // where that was already 1 (Docker sets it; several cloud images
            // ship it set) the check passed, the apply never ran, and
            // `/etc/sysctl.d/k8s.conf` was never written: the two
            // `bridge-nf-call-*` values were absent, and NOTHING persisted
            // across a reboot — including the `ip_forward` the check had just
            // read, which belonged to whatever had set it.
            //
            // Both halves, and deliberately NOT the bridge keys: they do not
            // exist in /proc until `br_netfilter` is loaded, so asking for
            // them here would fail the check on a kernel that has the module
            // built in but has not registered the sysctls yet, and send this
            // recipe into a `sysctl --system` that cannot succeed. The live
            // values are the node preflight's job (it measures
            // `bridge-nf-call-iptables`), which is the division of labour the
            // rest of this file already describes: the recipe persists, the
            // preflight measures.
            check: "test -f /etc/sysctl.d/k8s.conf && \
                    [ \"$(sysctl -n net.ipv4.ip_forward 2>/dev/null)\" = \"1\" ]"
                .to_string(),
            apply: "printf 'net.bridge.bridge-nf-call-iptables=1\\nnet.ipv4.ip_forward=1\\n\
                    net.bridge.bridge-nf-call-ip6tables=1\\n' > /etc/sysctl.d/k8s.conf && \
                    sysctl --system"
                .to_string(),
            offline: Some(
                "printf 'net.bridge.bridge-nf-call-iptables=1\\nnet.ipv4.ip_forward=1\\n\
                 net.bridge.bridge-nf-call-ip6tables=1\\n' > /etc/sysctl.d/k8s.conf"
                    .to_string(),
            ),
        },
    ];
    all.extend(cni_prereq_recipes());
    all
}

/// The node prerequisites a pod-network PROFILE needs, on top of the kubelet's
/// own (swap off, `overlay`/`br_netfilter`, the three sysctls above).
///
/// Part of `k8s_config_recipes` — the no-network subset — for the one reason
/// this file exists: the golden image and a host prepared live by
/// `cluster apply` must end up IDENTICAL. A module the bootstrap loads but the
/// image lacks is a cluster that works on a re-prepared host and fails on a
/// fresh one, which is the hardest class of difference to see.
///
/// The set is the UNION over every profile and dataplane, because the image is
/// built long before a cluster chooses one. A loaded module nobody uses costs
/// a few hundred KiB; a missing one costs a dataplane.
///
/// **What it deliberately does NOT do.** It does not mount bpffs and it does
/// not move anything to cgroup v2. Both are already true on the distros this
/// image is built from (systemd auto-mounts `/sys/fs/bpf`; the unified
/// hierarchy has been the default since Ubuntu 22.04), and writing over a
/// working system to satisfy a checklist is how a build breaks something it
/// did not need to touch. They are VERIFIED instead, by the node preflight —
/// a check that fails loudly beats a change that silently did nothing.
pub(crate) fn cni_prereq_recipes() -> Vec<HostRecipe> {
    // Named explicitly rather than computed from the profile table, so this
    // file reads as what actually lands on a node. The test
    // `the_modules_cover_every_profile` proves the two agree, which is the
    // part that would otherwise rot.
    let modules = [
        "vxlan",        // cilium / calico / flannel VXLAN
        "geneve",       // cilium geneve
        "ipip",         // calico ipip
        "ip_tables",    // calico and flannel program iptables directly
        "nf_conntrack", // and both read conntrack
        // kube-proxy in `ipvs` mode needs the scheduler modules. Without them
        // it starts, logs a line nobody reads, and silently serves iptables —
        // a mode that reports itself as configured and is not.
        "ip_vs",
        "ip_vs_rr",
        "ip_vs_wrr",
        "ip_vs_sh",
    ];
    const MODULES_FILE: &str = "/etc/modules-load.d/delonix-cni.conf";
    let lines = modules.join("\\n");
    // The check reads the FILE, not `lsmod`: a module can be built into the
    // kernel (never listed by `lsmod`) and `modprobe` still succeeds, so
    // checking `lsmod` would re-run the recipe forever on such a kernel.
    let check = format!("test -f {MODULES_FILE}");
    vec![
        HostRecipe {
            name: "network-profile kernel modules persisted",
            check,
            apply: format!(
                "printf '{lines}\\n' > {MODULES_FILE} && \
                 for m in {}; do modprobe $m || true; done",
                modules.join(" ")
            ),
            // `|| true` on the modprobe and ONLY there: a kernel with one of
            // these built in, or without the ipvs schedulers, must not fail
            // the whole host preparation — the profile that needs a missing
            // module is refused by the preflight, by name, which is a better
            // place to say it than here.
            offline: Some(format!("printf '{lines}\\n' > {MODULES_FILE}")),
        },
        HostRecipe {
            name: "network-profile sysctls applied",
            // One file for every profile, so the IMAGE does not have to know
            // which one it will run. `rp_filter=0` is Calico's own documented
            // requirement (its `calico-node` refuses to start otherwise); the
            // two arp_* values are what a VXLAN/IPVS node needs to answer ARP
            // for a service address on the right interface.
            check: "test -f /etc/sysctl.d/delonix-cni.conf".to_string(),
            apply: "printf 'net.ipv4.conf.all.rp_filter=0\\n\
                    net.ipv4.conf.default.rp_filter=0\\n\
                    net.ipv4.conf.all.arp_announce=2\\n\
                    net.ipv4.conf.all.arp_ignore=1\\n' > /etc/sysctl.d/delonix-cni.conf && \
                    sysctl --system"
                .to_string(),
            offline: Some(
                "printf 'net.ipv4.conf.all.rp_filter=0\\n\
                 net.ipv4.conf.default.rp_filter=0\\n\
                 net.ipv4.conf.all.arp_announce=2\\n\
                 net.ipv4.conf.all.arp_ignore=1\\n' > /etc/sysctl.d/delonix-cni.conf"
                    .to_string(),
            ),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::vmimage::DEFAULT_K8S_VERSION;

    /// A version for the cases that are not ABOUT the version — concrete,
    /// because the catalogue no longer accepts "unspecified", and deliberately
    /// NOT `DEFAULT_K8S_VERSION`: these tests must not start passing or
    /// failing because the default moved.
    const ANY: &str = "1.33";

    #[test]
    fn extra_packages_enter_the_install_recipe() {
        let recipes = k8s_host_recipes(ANY, &["ipvsadm".to_string()]);
        let install = recipes
            .iter()
            .find(|r| r.name.contains("installed"))
            .unwrap();
        assert!(install.apply.contains("ipvsadm"));
        assert!(install.apply.contains("kubeadm"));
    }

    #[test]
    fn explicit_k8s_version_enters_the_repo() {
        let recipes = k8s_host_recipes("1.30", &[]);
        let repo_step = recipes
            .iter()
            .find(|r| r.name.contains("repository"))
            .unwrap();
        assert!(repo_step.apply.contains("stable:/v1.30"));
    }

    /// B1: the install recipe's check has to name the VERSION. `command -v
    /// kubeadm` passes on every node built from a golden image, which is how
    /// `spec.k8sVersion` became a field that installed nothing.
    #[test]
    fn the_install_check_names_the_requested_minor() {
        let install = |v: &str| {
            k8s_host_recipes(v, &[])
                .into_iter()
                .find(|r| r.name.contains("installed"))
                .unwrap()
        };
        let r = install("1.37");
        assert!(r.check.contains("kubeadm version"), "{}", r.check);
        // The dot is ESCAPED for grep (`^v1.37\.`), so `v1_37` cannot match
        // and neither can `v1.375`. Raw string, or this assertion tests its
        // own escaping instead of the check.
        assert!(r.check.contains(r"^v1.37\."), "{}", r.check);
        // The old check, which passed on any node with any kubeadm.
        assert!(!r.check.contains("command -v kubeadm"), "{}", r.check);
        // A patch request still checks the MINOR: the apt repo only exists at
        // minor level, so the patch is whatever it publishes today, and
        // demanding one would reinstall on every run.
        assert!(install("1.37.4").check.contains(r"^v1.37\."));
        // And the minor it names follows the request, so a 1.35 manifest on a
        // 1.37 node does not pass.
        assert!(install("1.35").check.contains(r"^v1.35\."));
        assert!(!install("1.35").check.contains("1.37"));
    }

    /// The repo recipe is reachable on its own, because the upgrade path runs
    /// exactly it (`cluster::bump_k8s_packages`) rather than a second copy.
    #[test]
    fn the_repo_recipe_is_the_one_the_catalogue_uses() {
        let standalone = k8s_repo_recipe("1.37");
        let from_catalogue = k8s_host_recipes("1.37", &[])
            .into_iter()
            .find(|r| r.name.contains("repository"))
            .unwrap();
        assert_eq!(standalone, from_catalogue);
        // And it is the FIRST, because nothing else can run before the
        // repository it installs from exists.
        assert_eq!(k8s_host_recipes("1.37", &[])[0], standalone);
    }

    #[test]
    fn k8s_patch_version_is_truncated_to_major_minor_in_the_repo() {
        // BUG regression guard: `valid_version` (cluster.rs) explicitly
        // accepts a patch version like "1.31.2" (its own doc-comment says
        // so) but pkgs.k8s.io only ever publishes MINOR-level repo
        // directories — the untruncated version produced a 404 repo URL,
        // failing `apt-get update` on every host, well past manifest
        // validation.
        let recipes = k8s_host_recipes("1.31.2", &[]);
        let repo_step = recipes
            .iter()
            .find(|r| r.name.contains("repository"))
            .unwrap();
        assert!(
            repo_step.apply.contains("stable:/v1.31/"),
            "{}",
            repo_step.apply
        );
        assert!(!repo_step.apply.contains("v1.31.2"));
    }

    #[test]
    fn major_minor_truncates_only_when_there_is_a_third_component() {
        assert_eq!(super::major_minor("1.31.2"), "1.31");
        assert_eq!(super::major_minor("1.31"), "1.31");
        assert_eq!(super::major_minor("1"), "1");
    }

    /// REGRESSION (2026-10-15): this test was previously named after the
    /// `stable:/v1.31` repo it expected, and asserted the BUG — that an
    /// omitted version produced that repo — while `DEFAULT_K8S_VERSION` said
    /// 1.36. It passed happily, because it only ever checked this default in
    /// isolation from the one it was supposed to agree with.
    #[test]
    fn no_version_uses_the_default_version() {
        let repo = k8s_repo_version(&resolve_k8s_version(None));
        assert_eq!(repo, format!("stable:/v{DEFAULT_K8S_VERSION}"));
        assert!(
            !repo.contains("v1.31"),
            "the 1.31-independent default came back: {repo}"
        );
    }

    /// `"stable"` is the one non-numeric input the resolver still special-cases
    /// (no entry point can reach it — `cluster::valid_version` rejects
    /// letters), and it must NOT leave the version unpinned.
    #[test]
    fn stable_resolves_to_the_default_version() {
        assert_eq!(resolve_k8s_version(Some("stable")), DEFAULT_K8S_VERSION);
        assert_eq!(resolve_k8s_version(None), DEFAULT_K8S_VERSION);
        assert_eq!(resolve_k8s_version(Some("1.34")), "1.34");
    }

    #[test]
    fn seven_recipes_by_default() {
        // 2 that need the network (repo + packages) + 5 that do not (swap, the
        // kubelet's modules and sysctls, the profiles' modules and sysctls).
        //
        // `ANY` and not `None`: #848 made `k8s_host_recipes` take a CONCRETE
        // version, so "the caller did not choose" is resolved once by
        // `resolve_k8s_version` and never again in here. The catalogue's SIZE
        // does not depend on the version, so any pinned value serves.
        assert_eq!(k8s_host_recipes(ANY, &[]).len(), 7);
    }

    #[test]
    fn config_recipes_are_the_network_free_subset() {
        let config = k8s_config_recipes();
        assert_eq!(
            config.len(),
            5,
            "swap + the kubelet's modules/sysctls + the network profiles' modules/sysctls"
        );
        // The guarantee that matters to the offline build: NONE touches the network.
        for r in &config {
            let cmd = r.apply_offline();
            assert!(
                !cmd.contains("curl") && !cmd.contains("apt-get") && !cmd.contains("https://"),
                "recipe '{}' needs the network: {cmd}",
                r.name
            );
            // And none of them has a live effect in the virt-customize chroot,
            // whose kernel is the BUILD HOST's: a `modprobe` or a `sysctl
            // --system` there configures the wrong machine.
            assert!(
                !cmd.contains("modprobe") && !cmd.contains("sysctl --system"),
                "recipe '{}' has a live effect on the offline path: {cmd}",
                r.name
            );
        }
        // And they are exactly the tail of the full catalogue (they do not diverge).
        let all = k8s_host_recipes(ANY, &[]);
        assert_eq!(&all[2..], &config[..], "the last 5 have to be the same");
    }

    /// **The invariant both B3 and B4 broke.** Every recipe whose `apply`
    /// persists something by writing a FILE must have a `check` that asks
    /// about that same file.
    ///
    /// Written as a property over the whole catalogue rather than as two
    /// assertions about two recipes, because the two bugs it guards were
    /// independent instances of one mistake — a check weaker than its own
    /// apply — and a third recipe added tomorrow would have reproduced it.
    /// `prepare_host` SKIPS the apply when the check passes, so a check that
    /// does not cover the apply is a way to not do work that was never done.
    ///
    /// Historically: the modules recipe checked `lsmod` (so a host where
    /// Docker had loaded them never got `/etc/modules-load.d/k8s.conf`, and
    /// lost the modules at its next reboot) and the sysctl recipe checked
    /// `net.ipv4.ip_forward` alone (so a host where it was already 1 never got
    /// `/etc/sysctl.d/k8s.conf`, and persisted none of the three values).
    #[test]
    fn every_recipe_that_writes_a_file_checks_for_that_file() {
        let mut asserted = 0;
        for r in k8s_host_recipes(ANY, &[]) {
            // The file each apply persists: the target of its `> /path`
            // redirect. Taken from `apply_offline`, which is the pure
            // persistence half of every recipe here.
            for path in r
                .apply_offline()
                .split("> ")
                .skip(1)
                .filter_map(|rest| rest.split_whitespace().next())
                .filter(|p| p.starts_with('/') && !p.starts_with("/dev/"))
            {
                assert!(
                    r.check.contains(path),
                    "recipe '{}' persists {path} but its check never mentions it, so \
                     `prepare_host` can skip the apply on a host that does not have it: \
                     check = {}",
                    r.name,
                    r.check
                );
                asserted += 1;
            }
        }
        // The test must not pass by finding nothing to check — the exact way a
        // test of mine has passed for the wrong reason before.
        assert!(
            asserted >= 4,
            "only {asserted} file-writing recipes found; the parse above stopped matching"
        );
    }

    /// B4, named: the module check must survive a host where something else
    /// already loaded the modules, and a kernel that has them built in.
    #[test]
    fn the_module_check_asks_for_persistence_and_not_only_lsmod() {
        let recipes = k8s_host_recipes(ANY, &[]);
        let modules = recipes
            .iter()
            .find(|r| r.name.contains("kernel modules loaded"))
            .unwrap();
        assert!(modules.check.contains("/etc/modules-load.d/k8s.conf"));
        // Built into the kernel: never listed by `lsmod`, so `lsmod` alone
        // would re-run this recipe on every single apply.
        assert!(modules.check.contains("/sys/module/overlay"));
        assert!(modules.check.contains("/sys/module/br_netfilter"));
    }

    /// B3, named: the sysctl check must ask for the file, and must NOT ask for
    /// the bridge keys — they do not exist in /proc before `br_netfilter`
    /// registers them, and a check that cannot pass sends this recipe into a
    /// `sysctl --system` that cannot succeed.
    #[test]
    fn the_sysctl_check_asks_for_the_file_and_not_for_the_bridge_keys() {
        let recipes = k8s_host_recipes(ANY, &[]);
        let sysctls = recipes
            .iter()
            .find(|r| r.name.contains("network sysctls"))
            .unwrap();
        assert!(sysctls.check.contains("/etc/sysctl.d/k8s.conf"));
        assert!(sysctls.check.contains("net.ipv4.ip_forward"));
        assert!(
            !sysctls.check.contains("bridge-nf-call"),
            "the bridge keys are the preflight's to measure: {}",
            sysctls.check
        );
    }

    /// The module list is written out by hand so the file reads as what lands
    /// on a node. This is what stops it rotting: every module any profile
    /// declares it needs has to be in it, for every dataplane that profile
    /// renders.
    #[test]
    fn the_modules_cover_every_profile() {
        use super::super::net_profiles::Profile;
        let recipes = cni_prereq_recipes();
        let modules = &recipes
            .iter()
            .find(|r| r.name.contains("kernel modules"))
            .unwrap()
            .apply;
        for p in [Profile::Cilium, Profile::Calico, Profile::Flannel] {
            for dp in p.dataplanes() {
                for m in p.required_modules(dp) {
                    assert!(
                        modules.contains(m),
                        "{} needs module {m} on {dp} and the recipe does not persist it: {modules}",
                        p.name()
                    );
                }
            }
        }
        // And the ipvs schedulers, which no profile declares (they belong to
        // kube-proxy, not to a CNI) but `kubeProxy: ipvs` needs.
        for m in ["ip_vs", "ip_vs_rr", "ip_vs_wrr", "ip_vs_sh"] {
            assert!(modules.contains(m), "{m}: {modules}");
        }
    }
}
