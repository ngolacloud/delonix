//! `vm.yaml`'s small-image fields: `slim`, `autostart`, `budget`, `kernel`,
//! `initrd` and `boot` — the Vmfile's `SLIM`, `AUTOSTART`, `BUDGET`, `KERNEL`,
//! `INITRD` and `BOOT` (ADR-0103) — and `bootstrap`, the Vmfile's
//! `FROM scratch` + `BOOTSTRAP` (ADR-0110), for the compose-style front end.
//!
//! **One meaning, by construction.** Each field is written as the argument of
//! its Vmfile instruction and read by that instruction's own parser
//! (`vmfile_slim::parse_slim`, `vmfile_kernel::parse_kernel`, …). There is no
//! second set of rules to drift: what the Vmfile refuses, `vm.yaml` refuses,
//! with the same words. What makes that safe is [`word`]: every value that
//! goes into the argument text is a single word, so a YAML value cannot carry
//! a second flag (`locales: ["pt --docs=on"]` is refused, not parsed as two).

use serde::Deserialize;

use super::vmfile_bootstrap::{self as bootstrap_rs, Bootstrap};
use super::vmfile_kernel::{self as kernel, BootSpec, KernelSpec};
use super::vmfile_slim::{self as slim, Autostart, Slim};

/// `slim:` — what never goes in (`SLIM`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct SlimSpec {
    /// `false`: no `/usr/share/{doc,man,info}` (`--docs=off`).
    pub(crate) docs: Option<bool>,
    /// `false`: no Recommends/Suggests, no weak dependencies (`--recommends=off`).
    pub(crate) recommends: Option<bool>,
    /// The message catalogs to keep (`--locales=pt,en`).
    pub(crate) locales: Option<Vec<String>>,
}

/// `autostart:` — the units enabled at boot (`AUTOSTART`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct AutostartSpec {
    /// Every OTHER enabled unit is disabled (`--only`), the engine's plumbing
    /// kept.
    pub(crate) only: bool,
    pub(crate) units: Vec<String>,
}

/// `kernel:` — the kernel the image boots (`KERNEL`). One of `package` or
/// `file`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct KernelYaml {
    pub(crate) package: Option<String>,
    /// Relative to the `vm.yaml`'s folder, and confined to it.
    pub(crate) file: Option<String>,
    pub(crate) purge_others: bool,
}

/// `initrd:` — the initrd's drivers (`INITRD`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InitrdSpec {
    pub(crate) modules: Vec<String>,
}

/// `boot:` — how the image boots (`BOOT`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BootYaml {
    /// `firmware` or `direct`.
    pub(crate) mode: String,
    /// After `root=… ro` (default `console=ttyS0`); `direct` only.
    #[serde(default)]
    pub(crate) cmdline: Option<String>,
    /// grub, shim and the boot partitions leave the image (`--purge-bootloader`);
    /// `direct` only.
    #[serde(default)]
    pub(crate) purge_bootloader: bool,
}

/// `bootstrap:` — build `distro`:`release` from packages into an empty disk
/// instead of starting from its cloud image (`FROM scratch` +
/// `BOOTSTRAP <distro>:<release>`). Written `true`, or `{include: [pkg, …]}`
/// for packages added to the floor in the same transaction.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "serde_yaml::Value")]
pub(crate) struct BootstrapYaml {
    pub(crate) on: bool,
    pub(crate) include: Vec<String>,
}

impl TryFrom<serde_yaml::Value> for BootstrapYaml {
    type Error = String;

    fn try_from(v: serde_yaml::Value) -> Result<Self, String> {
        use serde_yaml::Value;
        const SHAPE: &str =
            "bootstrap: `true`, or `{include: [pkg, …]}` — the release is `distro` + `release`";
        match v {
            Value::Bool(on) => Ok(Self {
                on,
                include: Vec::new(),
            }),
            Value::Mapping(m) => {
                let mut include = Vec::new();
                for (k, v) in m {
                    match (k.as_str(), v) {
                        (Some("include"), Value::Sequence(items)) => {
                            for i in items {
                                match i {
                                    Value::String(s) => include.push(s),
                                    _ => return Err(SHAPE.into()),
                                }
                            }
                        }
                        _ => return Err(SHAPE.into()),
                    }
                }
                Ok(Self { on: true, include })
            }
            _ => Err(SHAPE.into()),
        }
    }
}

/// One word of an instruction's argument: not empty, no whitespace, no control
/// character. It is what keeps a YAML value from becoming two flags.
fn word<'a>(field: &str, v: &'a str) -> Result<&'a str, String> {
    if v.is_empty() || v.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{field}: '{v}' must be one word, with no spaces"));
    }
    Ok(v)
}

fn words(field: &str, vs: &[String]) -> Result<String, String> {
    vs.iter()
        .map(|v| word(field, v).map(str::to_string))
        .collect::<Result<Vec<_>, _>>()
        .map(|w| w.join(","))
}

fn on_off(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// `slim:` as `SLIM`.
pub(crate) fn slim(s: &SlimSpec) -> Result<Slim, String> {
    let mut arg = Vec::new();
    if let Some(d) = s.docs {
        arg.push(format!("--docs={}", on_off(d)));
    }
    if let Some(r) = s.recommends {
        arg.push(format!("--recommends={}", on_off(r)));
    }
    if let Some(l) = &s.locales {
        arg.push(format!("--locales={}", words("slim.locales", l)?));
    }
    slim::parse_slim(&arg.join(" "))
}

/// `autostart:` as `AUTOSTART`.
pub(crate) fn autostart(a: &AutostartSpec) -> Result<Autostart, String> {
    let mut arg = Vec::new();
    if a.only {
        arg.push("--only".to_string());
    }
    for u in &a.units {
        arg.push(word("autostart.units", u)?.to_string());
    }
    let mut out = Autostart::default();
    slim::parse_autostart(&arg.join(" "), &mut out)?;
    Ok(out)
}

/// `kernel:` as `KERNEL`.
pub(crate) fn kernel(k: &KernelYaml) -> Result<KernelSpec, String> {
    let mut arg = match (&k.package, &k.file) {
        (Some(p), None) => word("kernel.package", p)?.to_string(),
        (None, Some(f)) => format!("--file={}", word("kernel.file", f)?),
        (Some(_), Some(_)) => {
            return Err("kernel: give `package` or `file`, not both".into());
        }
        (None, None) => {
            return Err(
                "kernel: needs `package` (linux-image-cloud-amd64, kernel-core) or `file`".into(),
            );
        }
    };
    if k.purge_others {
        arg.push_str(" --purge-others");
    }
    kernel::parse_kernel(&arg)
}

/// `initrd:` as `INITRD`.
pub(crate) fn initrd(i: &InitrdSpec) -> Result<Vec<String>, String> {
    kernel::parse_initrd(&format!(
        "--modules={}",
        words("initrd.modules", &i.modules)?
    ))
}

/// `boot:` as `BOOT`. The command line is the rest of the instruction's line,
/// so it may hold spaces; `parse_boot` refuses quotes, backslashes and `root=`.
pub(crate) fn boot(b: &BootYaml) -> Result<BootSpec, String> {
    let mut arg = word("boot.mode", &b.mode)?.to_string();
    // Before `--cmdline=`, whose unquoted value runs to the end of the line.
    if b.purge_bootloader {
        arg.push_str(" --purge-bootloader");
    }
    if let Some(c) = &b.cmdline {
        if c.contains('\n') {
            return Err("boot.cmdline: one line".into());
        }
        arg.push_str(&format!(" --cmdline={c}"));
    }
    kernel::parse_boot(&arg)
}

/// `bootstrap:` as `BOOTSTRAP`, for the release `distro`:`release` names.
/// `false` is no bootstrap: the image starts from the cloud image.
pub(crate) fn bootstrap(reference: &str, b: &BootstrapYaml) -> Result<Option<Bootstrap>, String> {
    if !b.on {
        return Ok(None);
    }
    let mut arg = word("bootstrap", reference)?.to_string();
    if !b.include.is_empty() {
        arg.push_str(&format!(
            " --include={}",
            words("bootstrap.include", &b.include)?
        ));
    }
    bootstrap_rs::parse_bootstrap(&arg).map(Some)
}

/// `budget:` as `BUDGET`.
pub(crate) fn budget(b: &str) -> Result<u64, String> {
    slim::parse_budget(word("budget", b)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_field_means_what_its_instruction_means() {
        let s = slim(&SlimSpec {
            docs: Some(false),
            recommends: Some(false),
            locales: Some(vec!["pt".into(), "en".into()]),
        })
        .unwrap();
        assert_eq!(
            s,
            slim::parse_slim("--docs=off --recommends=off --locales=pt,en").unwrap()
        );

        let a = autostart(&AutostartSpec {
            only: true,
            units: vec!["smbd".into(), "fstrim.timer".into()],
        })
        .unwrap();
        let mut want = Autostart::default();
        slim::parse_autostart("--only smbd fstrim.timer", &mut want).unwrap();
        assert_eq!(a, want);

        assert_eq!(
            kernel(&KernelYaml {
                package: Some("linux-image-cloud-amd64".into()),
                purge_others: true,
                ..Default::default()
            })
            .unwrap(),
            kernel::parse_kernel("linux-image-cloud-amd64 --purge-others").unwrap()
        );
        assert_eq!(
            kernel(&KernelYaml {
                file: Some("kernels/bzImage".into()),
                ..Default::default()
            })
            .unwrap()
            .file(),
            Some("kernels/bzImage")
        );
        assert_eq!(
            initrd(&InitrdSpec {
                modules: vec!["virtio_blk".into(), "ext4".into()]
            })
            .unwrap(),
            vec!["virtio_blk", "ext4"]
        );
        assert_eq!(
            boot(&BootYaml {
                mode: "direct".into(),
                cmdline: Some("console=ttyS0 quiet".into()),
                ..Default::default()
            })
            .unwrap(),
            kernel::parse_boot("direct --cmdline=\"console=ttyS0 quiet\"").unwrap()
        );
        assert_eq!(
            boot(&BootYaml {
                mode: "direct".into(),
                cmdline: Some("console=ttyS0 quiet".into()),
                purge_bootloader: true,
            })
            .unwrap(),
            kernel::parse_boot("direct --purge-bootloader --cmdline=\"console=ttyS0 quiet\"")
                .unwrap()
        );
        assert_eq!(budget("1G").unwrap(), 1 << 30);
        assert_eq!(
            bootstrap(
                "debian:trixie",
                &BootstrapYaml {
                    on: true,
                    include: vec!["samba".into(), "curl".into()],
                }
            )
            .unwrap(),
            Some(bootstrap_rs::parse_bootstrap("debian:trixie --include=samba,curl").unwrap())
        );
        assert_eq!(
            bootstrap(
                "ubuntu:24.04",
                &BootstrapYaml {
                    on: true,
                    ..Default::default()
                }
            )
            .unwrap(),
            Some(bootstrap_rs::parse_bootstrap("ubuntu:24.04").unwrap())
        );
        assert_eq!(
            bootstrap("debian:trixie", &BootstrapYaml::default()).unwrap(),
            None
        );
    }

    /// The Vmfile's refusals are `vm.yaml`'s, word for word — and a value
    /// cannot smuggle a second flag.
    #[test]
    fn refusals_are_the_instructions_and_values_stay_one_word() {
        let e = slim(&SlimSpec::default()).unwrap_err();
        assert!(e.contains("SLIM needs at least one"), "{e}");
        let e = slim(&SlimSpec {
            locales: Some(vec!["pt --docs=on".into()]),
            ..Default::default()
        })
        .unwrap_err();
        assert!(e.contains("one word"), "{e}");
        assert!(autostart(&AutostartSpec {
            units: vec!["smbd --only".into()],
            ..Default::default()
        })
        .is_err());
        assert!(
            autostart(&AutostartSpec {
                units: vec!["x.mount".into()],
                ..Default::default()
            })
            .is_err(),
            "only service/socket/timer/path, as in the Vmfile"
        );

        let both = kernel(&KernelYaml {
            package: Some("k".into()),
            file: Some("f".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(both.contains("not both"), "{both}");
        assert!(kernel(&KernelYaml::default()).is_err());
        assert!(kernel(&KernelYaml {
            package: Some("k --file=x".into()),
            ..Default::default()
        })
        .is_err());

        assert!(initrd(&InitrdSpec { modules: vec![] }).is_err());
        assert!(initrd(&InitrdSpec {
            modules: vec!["VIRTIO".into()]
        })
        .is_err());

        assert!(boot(&BootYaml {
            mode: "uki".into(),
            cmdline: None,
            ..Default::default()
        })
        .is_err());
        let e = boot(&BootYaml {
            mode: "direct".into(),
            cmdline: Some("root=/dev/vda1".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(e.contains("must not set root="), "{e}");
        assert!(boot(&BootYaml {
            mode: "firmware".into(),
            cmdline: Some("quiet".into()),
            ..Default::default()
        })
        .is_err());
        let e = boot(&BootYaml {
            mode: "firmware".into(),
            purge_bootloader: true,
            ..Default::default()
        })
        .unwrap_err();
        assert!(e.contains("leaves an image nothing can boot"), "{e}");
        assert!(boot(&BootYaml {
            mode: "direct".into(),
            cmdline: Some("a\nb".into()),
            ..Default::default()
        })
        .is_err());

        assert!(budget("1 G").is_err());
        assert!(budget("lots").is_err());

        let on = |include: &[&str]| BootstrapYaml {
            on: true,
            include: include.iter().map(|s| s.to_string()).collect(),
        };
        let e = bootstrap("debian:bullseye", &on(&[])).unwrap_err();
        assert!(e.contains("no floor has been booted"), "{e}");
        let e = bootstrap("debian:trixie", &on(&["samba --with=x"])).unwrap_err();
        assert!(e.contains("one word"), "{e}");
        let e = bootstrap("debian:trixie", &on(&["Samba"])).unwrap_err();
        assert!(e.contains("not a package name"), "{e}");
    }

    /// `bootstrap:` is `true`, `false` or `{include: […]}`; any other shape
    /// is refused naming the two it takes, never half-read.
    #[test]
    fn bootstrap_takes_true_or_an_include_list() {
        let y = |s: &str| serde_yaml::from_str::<BootstrapYaml>(s);
        let t = y("true").unwrap();
        assert!(t.on && t.include.is_empty());
        assert!(!y("false").unwrap().on);
        let w = y("{include: [samba, curl]}").unwrap();
        assert!(w.on);
        assert_eq!(w.include, vec!["samba", "curl"]);
        assert!(y("{}").unwrap().on);
        for bad in [
            "debian:trixie",
            "{release: trixie}",
            "{include: samba}",
            "{include: [1]}",
            "[samba]",
        ] {
            let e = y(bad).unwrap_err().to_string();
            assert!(e.contains("bootstrap: `true`, or `{include:"), "{bad}: {e}");
        }
    }
}
