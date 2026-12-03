// Copyright (c) 2026 Kata Containers contributors
//
// SPDX-License-Identifier: Apache-2.0

//! The host's kernel modules: which one a device needs, loading it with the
//! host's own modprobe as kata-deploy does, and configuring the node to do the
//! same at boot. Not libkmod: whether a `.ko.zst` loads would then depend on
//! how the *container's* libkmod was built.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use pcilibs_rs::DRIVER_VFIO_PCI_TYPE;
use tempfile::NamedTempFile;

use crate::p2p;

/// Where a distribution installs the programs this tool runs on the node,
/// as the paths look after the chroot.
const HOST_PROGRAM_DIRS: &[&str] = &["/usr/sbin", "/sbin", "/usr/bin", "/bin"];

/// The running kernel's alias table on the node. Read from `/proc` rather
/// than `uname`, which in a container reports the image's idea of things.
pub fn modules_alias(host_root: &Path, proc: &Path) -> Result<PathBuf> {
    let osrelease = proc.join("sys/kernel/osrelease");
    let release = fs::read_to_string(&osrelease)
        .with_context(|| format!("read the kernel release from {}", osrelease.display()))?;

    Ok(host_root
        .join("lib/modules")
        .join(release.trim())
        .join("modules.alias"))
}

pub fn modprobe(host_root: &Path, module: &str) -> Result<()> {
    let modprobe = find_host_program(host_root, &["modprobe"], "install kmod on the node")?;
    run_host(host_root, &modprobe, &[module])?;

    Ok(())
}

/// Runs a node program after a `chroot` into the host root, so the program
/// loads the node's libraries and reads the node's files. kata-deploy runs the
/// host's modprobe the same way. `program` is a path [`find_host_program`]
/// returned. Returns the program's stdout.
pub fn run_host(host_root: &Path, program: &str, args: &[&str]) -> Result<String> {
    let root = std::ffi::CString::new(host_root.as_os_str().as_bytes())
        .with_context(|| format!("{} contains a NUL", host_root.display()))?;
    let mut command = Command::new(program);
    command.args(args);

    // SAFETY: chroot and chdir are async-signal-safe, all pre_exec allows.
    unsafe {
        command.pre_exec(move || {
            if libc::chroot(root.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::chdir(c"/".as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let invocation = format!("host {program} {}", args.join(" "));
    let output = command.output().with_context(|| {
        format!(
            "run {invocation} after chroot to {} (needs root and CAP_SYS_CHROOT)",
            host_root.display()
        )
    })?;

    stdout(&invocation, output)
}

fn stdout(invocation: &str, output: Output) -> Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        // mlxconfig prints its errors on stdout.
        let reason = match stderr.trim() {
            "" => stdout.trim(),
            stderr => stderr,
        };
        bail!("{invocation} failed ({}): {reason}", output.status);
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

const MODULES_LOAD: &str = "etc/modules-load.d/kata-device-provisioner.conf";
const MODPROBE: &str = "etc/modprobe.d/kata-device-provisioner.conf";
const UDEV_RULES: &str = "etc/udev/rules.d/71-kata-device-provisioner.rules";
/// The program the udev rules run: a copy of this binary, run as `probe` or
/// as `direct-translated`. It is in `/etc` beside the rules because that is on
/// the root filesystem when udev replays the add events, and writable on a
/// node whose `/usr` is not.
const PROBE: &str = "etc/kata-device-provisioner/kata-device-provisioner";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// By vendor and device id, so the binding follows the card if it moves
    /// slot: `modprobe.d` for `vfio-pci`, a udev rule for a variant driver.
    Ids,
    /// By PCI address as well, for a function whose ids are shared with
    /// devices that must stay on the host: a management ConnectX PF and the
    /// node's data-path NICs.
    Address,
}

/// `driver_override` matches the driver name, modprobe the module name.
pub struct Claim {
    pub address: String,
    pub vendor: u16,
    pub device: u16,
    pub module: String,
    pub driver: String,
    pub scope: Scope,
}

/// The variants register an `override_only` alias, so they match nothing until
/// something writes `driver_override`, which no modprobe file can do.
pub fn needs_driver_override(module: &str) -> bool {
    module.replace('-', "_") != "vfio_pci"
}

/// The match half of a rule: the ids, and the address too when the ids alone
/// would also claim devices that must stay on the host.
fn selector(actions: &str, vendor: u16, device: u16, address: Option<&str>) -> String {
    let kernel = address.map_or(String::new(), |address| format!(" KERNEL==\"{address}\","));
    format!(
        "ACTION==\"{actions}\", SUBSYSTEM==\"pci\",{kernel} ATTR{{vendor}}==\"0x{vendor:04x}\", \
         ATTR{{device}}==\"0x{device:04x}\""
    )
}

fn udev_rule(selector: &str, module: &str, driver: &str) -> String {
    format!(
        "{selector}, ATTR{{driver_override}}=\"{driver}\", {}\n",
        load_and_probe(module)
    )
}

/// A `driver_override` write neither loads the driver nor probes, and a module
/// already up when the event arrives attaches nothing, so the rule does both.
fn load_and_probe(module: &str) -> String {
    format!(
        "RUN{{builtin}}+=\"kmod load {module}\", \
         RUN+=\"/{PROBE} probe %k\""
    )
}

/// Make the kernel redo at boot what `bind` did by hand: `modprobe.d` hands
/// `vfio-pci` its ids as it loads, before another driver has looked at them,
/// and a udev rule carries whatever needs `driver_override`. Nothing runs as a
/// service and nothing gates the kubelet.
///
/// The kernel writes its own ACS bits when it enumerates a switch port, and
/// the port's udev `add` event follows. A rule on that event for each of
/// `ports` runs the installed binary, which sets Direct Translated P2P again
/// with the write `apply` does.
///
/// Returns the devices the rule is carrying.
pub fn persist(host_root: &Path, claims: &[Claim], ports: &[p2p::Port]) -> Result<Vec<String>> {
    // No `vfio_iommu_type1` entry: CONFIG_IOMMUFD_VFIO_CONTAINER kernels have
    // no such module and systemd-modules-load fails on it. It is a softdep of
    // `vfio`, so modprobe loads it where it exists.
    let mut modules: Vec<&str> = Vec::new();
    let mut ids = Vec::new();
    let mut overridden = Vec::new();
    let mut rules = Vec::new();

    for claim in claims {
        // A module named twice under different punctuation is the same module.
        if !modules
            .iter()
            .any(|held| held.replace('-', "_") == claim.module.replace('-', "_"))
        {
            modules.push(&claim.module);
        }
        match claim.scope {
            Scope::Ids if !needs_driver_override(&claim.module) => {
                ids.push(format!("{:04x}:{:04x}", claim.vendor, claim.device));
            }
            Scope::Ids => {
                overridden.push(claim.address.clone());
                rules.push(udev_rule(
                    &selector("add", claim.vendor, claim.device, None),
                    &claim.module,
                    &claim.driver,
                ));
            }
            Scope::Address => {
                let address = pcilibs_rs::normalize_bdf(&claim.address)
                    .with_context(|| format!("invalid PCI address {}", claim.address))?;
                // The host driver may claim the function before udev sees the
                // add event, or probe it between the DRIVER check and the
                // override write, so the detach rule also matches the bind
                // event the kernel sends for every driver but ours, and
                // finishes the takeover itself. The probe rule, after it in
                // file order, covers the unclaimed function.
                let detach = selector("add|bind", claim.vendor, claim.device, Some(&address));
                rules.push(format!(
                    "{detach}, DRIVER==\"?*\", DRIVER!=\"{driver}\", \
                     ATTR{{driver_override}}=\"{driver}\", \
                     ATTR{{driver/unbind}}=\"{address}\", {}\n",
                    load_and_probe(&claim.module),
                    driver = claim.driver
                ));
                rules.push(udev_rule(
                    &selector("add", claim.vendor, claim.device, Some(&address)),
                    &claim.module,
                    &claim.driver,
                ));
                overridden.push(address);
            }
        }
    }
    for port in ports {
        let address = pcilibs_rs::normalize_bdf(&port.address)
            .with_context(|| format!("invalid PCI address {}", port.address))?;
        // The other ports of the switch have the same ids, so the address is
        // part of the match.
        let add = selector("add", port.vendor, port.device, Some(&address));
        rules.push(format!("{add}, RUN+=\"/{PROBE} direct-translated %k\"\n"));
    }
    ids.sort();
    ids.dedup();
    // A detach rule has to precede its probe rule, so the rules are
    // deduplicated without sorting.
    let mut seen = std::collections::HashSet::new();
    rules.retain(|rule| seen.insert(rule.clone()));

    write(
        &host_root.join(MODULES_LOAD),
        &format!("{}\n", modules.join("\n")),
    )?;

    let options = match ids.is_empty() {
        true => String::new(),
        false => format!("options {DRIVER_VFIO_PCI_TYPE} ids={}\n", ids.join(",")),
    };
    write(&host_root.join(MODPROBE), &options)?;

    let rules_path = host_root.join(UDEV_RULES);
    let probe_path = host_root.join(PROBE);
    match rules.is_empty() {
        true => {
            remove(&rules_path)?;
            remove(&probe_path)?;
        }
        false => {
            // Before the rules, so no rule names a program that is not there.
            install_probe(&probe_path)?;
            write(&rules_path, &rules.concat())?;
        }
    }

    Ok(overridden)
}

pub fn unpersist(host_root: &Path) -> Result<()> {
    for path in [MODULES_LOAD, MODPROBE, UDEV_RULES, PROBE] {
        remove(&host_root.join(path))?;
    }

    Ok(())
}

/// The rules run on the host, outside this container, so the binary is copied
/// there. The image's binary is statically linked, which is what lets the copy
/// run against any host userspace, the initramfs included.
fn install_probe(path: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("find the running executable")?;
    let binary = fs::read(&exe).with_context(|| format!("read {}", exe.display()))?;

    write_with_mode(path, &binary, 0o755)
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", path.display())),
    }
}

pub(crate) fn write(path: &Path, contents: &str) -> Result<()> {
    write_with_mode(path, contents.as_bytes(), 0o644)
}

/// Written to a temporary file beside the target and renamed over it: a
/// repeat or interrupted `apply` leaves the previous file in place, never a
/// truncated one for udev, modprobe or NFD to read. The temporary name is
/// unique to this write, so two `apply` runs never write into the same file,
/// and the file is removed on drop if a step below fails.
fn write_with_mode(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    // Counted before they exist: each new directory needs its parent synced.
    let created = parent.ancestors().take_while(|dir| !dir.exists()).count();
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;

    let mut temporary = NamedTempFile::new_in(parent)
        .with_context(|| format!("create a temporary file in {}", parent.display()))?;
    temporary
        .write_all(contents)
        .with_context(|| format!("write {}", temporary.path().display()))?;
    // Created 0600, which the readers of these files cannot use.
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", temporary.path().display()))?;
    temporary
        .as_file()
        .sync_all()
        .with_context(|| format!("sync {}", temporary.path().display()))?;
    temporary
        .persist(path)
        .with_context(|| format!("rename a temporary file over {}", path.display()))?;

    // A rename is durable once its directory is synced, and a new directory
    // once its parent is. Without this a power loss after `apply` has returned
    // can bring the node back without the file.
    for dir in parent.ancestors().take(created + 1) {
        fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("sync {}", dir.display()))?;
    }

    Ok(())
}

/// The first of `names` found on the node, as its path looks after the
/// chroot. Every directory is searched for a name before the next name is
/// tried. `hint` says what the operator does when the node has none of them.
pub fn find_host_program(host_root: &Path, names: &[&str], hint: &str) -> Result<String> {
    names
        .iter()
        .flat_map(|name| {
            HOST_PROGRAM_DIRS
                .iter()
                .map(move |dir| format!("{dir}/{name}"))
        })
        .find(|path| host_root.join(path.trim_start_matches('/')).is_file())
        .with_context(|| {
            format!(
                "no {} in {} under {}: {hint}",
                names.join(" or "),
                HOST_PROGRAM_DIRS.join(", "),
                host_root.display()
            )
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use pcilibs_rs::testfs::{self, Fake};
    use rstest::{fixture, rstest};
    use std::fs;
    use tempfile::TempDir;

    #[fixture]
    pub(crate) fn host() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    pub(crate) fn add_file(root: &TempDir, path: &str) {
        let path = root.path().join(path.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\n").unwrap();
    }

    #[rstest]
    #[case::usr_sbin("/usr/sbin/modprobe")]
    #[case::sbin("/sbin/modprobe")]
    #[case::usr_bin("/usr/bin/modprobe")]
    #[case::bin("/bin/modprobe")]
    fn finds_a_program_wherever_the_distribution_put_it(host: TempDir, #[case] path: &str) {
        add_file(&host, path);

        assert_eq!(
            find_host_program(host.path(), &["modprobe"], "").unwrap(),
            path
        );
    }

    #[rstest]
    fn prefers_usr_sbin_when_several_exist(host: TempDir) {
        add_file(&host, "/bin/modprobe");
        add_file(&host, "/usr/sbin/modprobe");

        assert_eq!(
            find_host_program(host.path(), &["modprobe"], "").unwrap(),
            "/usr/sbin/modprobe"
        );
    }

    /// An earlier name is found first, even in a later directory.
    #[rstest]
    fn prefers_the_first_name_in_whichever_directory_it_is(host: TempDir) {
        add_file(&host, "/usr/sbin/second");
        add_file(&host, "/bin/first");

        assert_eq!(
            find_host_program(host.path(), &["first", "second"], "").unwrap(),
            "/bin/first"
        );
    }

    #[rstest]
    fn a_missing_program_is_reported_with_every_name_and_the_hint(host: TempDir) {
        let err = find_host_program(host.path(), &["first", "second"], "install both")
            .unwrap_err()
            .to_string();

        assert!(
            err.starts_with("no first or second in /usr/sbin, "),
            "{err}"
        );
        assert!(err.ends_with(": install both"), "{err}");
    }

    #[rstest]
    fn a_directory_named_modprobe_is_not_a_modprobe(host: TempDir) {
        fs::create_dir_all(host.path().join("sbin/modprobe")).unwrap();

        assert!(find_host_program(host.path(), &["modprobe"], "").is_err());
    }

    /// Without root the chroot fails. With root the empty host root has no
    /// such program. Nothing is executed in either case.
    #[rstest]
    fn a_program_that_cannot_be_started_is_reported_with_its_arguments(host: TempDir) {
        let err = run_host(host.path(), "/usr/sbin/modprobe", &["vfio_pci"])
            .unwrap_err()
            .to_string();

        assert!(err.contains("host /usr/sbin/modprobe vfio_pci"), "{err}");
        assert!(err.contains(&host.path().display().to_string()), "{err}");
    }

    /// modprobe prints its error on stderr. mlxconfig prints it on stdout.
    #[rstest]
    #[case::succeeded(0, "out\n", "a warning\n", Ok("out\n"))]
    #[case::failed(
        1 << 8,
        "out\n",
        "modprobe: FATAL: Module vfio_pci not found\n",
        Err("(exit status: 1): modprobe: FATAL: Module vfio_pci not found")
    )]
    #[case::failed_with_the_reason_on_stdout(
        3 << 8,
        "-E- Failed to open the device\n",
        "",
        Err("(exit status: 3): -E- Failed to open the device")
    )]
    fn the_exit_status_decides_between_stdout_and_an_error(
        #[case] wait_status: i32,
        #[case] printed: &str,
        #[case] stderr: &str,
        #[case] expected: Result<&str, &str>,
    ) {
        use std::os::unix::process::ExitStatusExt;
        let output = Output {
            status: std::process::ExitStatus::from_raw(wait_status),
            stdout: printed.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };

        let outcome = stdout("host /usr/sbin/tool", output).map_err(|e| e.to_string());

        let expected = expected
            .map(str::to_string)
            .map_err(|reason| format!("host /usr/sbin/tool failed {reason}"));
        assert_eq!(outcome, expected);
    }

    #[fixture]
    fn sysfs() -> Fake {
        testfs::fake()
    }

    #[rstest]
    fn loading_a_module_needs_a_modprobe_that_exists(host: TempDir) {
        let err = modprobe(host.path(), "vfio_pci").unwrap_err().to_string();

        assert!(err.contains("install kmod"), "{err}");
    }

    fn read(root: &TempDir, path: &str) -> String {
        fs::read_to_string(root.path().join(path)).unwrap()
    }

    fn claim(address: &str, device: u16, module: &str) -> Claim {
        Claim {
            address: address.to_string(),
            scope: Scope::Ids,
            vendor: 0x10de,
            device,
            module: module.to_string(),
            driver: module.to_string(),
        }
    }

    #[rstest]
    fn persists_the_stack_and_the_ids_vfio_pci_should_claim(host: TempDir) {
        let devices = [
            claim("0000:65:00.0", 0x2330, "vfio_pci"),
            claim("0000:ca:00.0", 0x2330, "vfio_pci"),
            claim("0000:06:00.0", 0x22a3, "vfio_pci"),
        ];

        assert!(persist(host.path(), &devices, &[]).unwrap().is_empty());

        // One entry for vfio_pci, not one per spelling of it.
        assert_eq!(read(&host, MODULES_LOAD), "vfio_pci\n");
        // Two GPUs of the same model are one id, and the NVSwitch is there too.
        assert_eq!(
            read(&host, MODPROBE),
            "options vfio-pci ids=10de:22a3,10de:2330\n"
        );
    }

    /// A reader that opened the file before the second `apply` still reads the
    /// old contents to the end: the new file is a new inode, not a rewrite of
    /// the one a boot may be reading.
    #[rstest]
    fn a_rewrite_replaces_the_file_and_leaves_no_temporary_file(host: TempDir) {
        let devices = [claim("0000:65:00.0", 0x2330, "vfio_pci")];
        let path = host.path().join(MODPROBE);
        persist(host.path(), &devices, &[]).unwrap();
        fs::write(&path, "stale\n").unwrap();
        let before = fs::File::open(&path).unwrap();

        persist(host.path(), &devices, &[]).unwrap();

        assert_eq!(std::io::read_to_string(before).unwrap(), "stale\n");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "options vfio-pci ids=10de:2330\n"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    /// A Grace GPU cannot be claimed from modprobe.d at all.
    #[rstest]
    fn claims_a_variant_device_through_a_udev_rule(host: TempDir) {
        let devices = [
            claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci"),
            claim("0000:65:00.0", 0x2330, "vfio_pci"),
        ];

        let overridden = persist(host.path(), &devices, &[]).unwrap();

        assert_eq!(overridden, ["0009:01:00.0"]);
        assert_eq!(
            read(&host, MODPROBE),
            "options vfio-pci ids=10de:2330\n",
            "a variant device's ids would hand it to the wrong driver"
        );

        assert_eq!(
            read(&host, MODULES_LOAD),
            "nvgrace_gpu_vfio_pci\nvfio_pci\n",
            "the variant module has to be up for the override to land"
        );

        let rules = read(&host, UDEV_RULES);
        assert!(rules.contains(r#"ATTR{device}=="0x2342""#), "{rules}");
        assert!(
            rules.contains(r#"ATTR{driver_override}="nvgrace_gpu_vfio_pci""#),
            "{rules}"
        );
        assert!(
            rules.contains("/etc/kata-device-provisioner/kata-device-provisioner probe %k"),
            "{rules}"
        );
        assert!(
            !rules.contains("0x2330"),
            "vfio-pci needs no rule, modprobe.d claims it: {rules}"
        );
    }

    /// The rules run this binary on the host, so `persist` puts a copy there
    /// with them, replaces a stale one whole, and leaves nothing else behind.
    #[rstest]
    fn installs_the_running_binary_for_the_rules_to_run(host: TempDir) {
        let devices = [claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci")];
        let probe = host.path().join(PROBE);
        persist(host.path(), &devices, &[]).unwrap();
        fs::write(&probe, "stale").unwrap();

        persist(host.path(), &devices, &[]).unwrap();

        assert_eq!(
            fs::read(&probe).unwrap(),
            fs::read(std::env::current_exe().unwrap()).unwrap()
        );
        assert_eq!(
            fs::metadata(&probe).unwrap().permissions().mode() & 0o777,
            0o755,
            "udev runs the file directly"
        );
        assert_eq!(fs::read_dir(probe.parent().unwrap()).unwrap().count(), 1);
    }

    /// `ids=` in modprobe.d claims the device, no rule is written, and a
    /// binary left by an earlier run goes with the rules.
    #[rstest]
    fn a_node_without_rules_gets_no_binary(host: TempDir) {
        persist(
            host.path(),
            &[claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci")],
            &[],
        )
        .unwrap();

        persist(
            host.path(),
            &[claim("0000:65:00.0", 0x2330, "vfio_pci")],
            &[],
        )
        .unwrap();

        assert!(!host.path().join(UDEV_RULES).exists());
        assert!(!host.path().join(PROBE).exists());
    }

    fn port(address: &str) -> p2p::Port {
        p2p::Port {
            address: address.to_string(),
            vendor: 0x15b3,
            device: 0x197c,
        }
    }

    /// `ids=` in modprobe.d claims the GPU, so the port rule is the only rule
    /// and the only reason the binary is on the node.
    #[rstest]
    #[case::uninstall(unpersist)]
    #[case::a_run_without_ports(|host: &Path| persist(host, &[], &[]).map(drop))]
    fn a_port_rule_alone_installs_the_binary_and_both_are_removed_together(
        host: TempDir,
        #[case] undo: fn(&Path) -> Result<()>,
    ) {
        let devices = [claim("0000:65:00.0", 0x2330, "vfio_pci")];

        persist(host.path(), &devices, &[port("0000:16:00.0")]).unwrap();

        assert_eq!(
            read(&host, UDEV_RULES),
            "ACTION==\"add\", SUBSYSTEM==\"pci\", KERNEL==\"0000:16:00.0\", \
             ATTR{vendor}==\"0x15b3\", ATTR{device}==\"0x197c\", \
             RUN+=\"/etc/kata-device-provisioner/kata-device-provisioner direct-translated %k\"\n"
        );
        assert!(host.path().join(PROBE).is_file());

        undo(host.path()).unwrap();

        assert!(!host.path().join(UDEV_RULES).exists());
        assert!(!host.path().join(PROBE).exists());
    }

    /// The port rules come after the claim rules. A port given under two
    /// spellings of its address has one rule.
    #[rstest]
    fn port_rules_follow_the_claim_rules(host: TempDir) {
        let devices = [claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci")];
        let ports = [port("16:00.0"), port("0000:16:00.0"), port("0000:16:01.0")];

        persist(host.path(), &devices, &ports).unwrap();

        let rules = read(&host, UDEV_RULES);
        let lines: Vec<&str> = rules.lines().collect();
        assert_eq!(lines.len(), 3, "{rules}");
        assert!(lines[0].contains("probe %k"), "{rules}");
        assert!(lines[1].contains("KERNEL==\"0000:16:00.0\""), "{rules}");
        assert!(lines[2].contains("KERNEL==\"0000:16:01.0\""), "{rules}");
    }

    /// The address is written into a rule file that udev parses.
    #[rstest]
    fn an_invalid_port_address_writes_no_rule_file(host: TempDir) {
        let err = persist(host.path(), &[], &[port("16:00.0\", RUN+=\"/bin/true")]).unwrap_err();

        assert!(err.to_string().contains("invalid PCI address"), "{err}");
        assert!(!host.path().join(UDEV_RULES).exists());
    }

    /// Pinned verbatim. The match, override and load clauses were validated on
    /// a GH200; the RUN program has run only in the tests of `probe.rs`.
    /// Changing any clause means re-testing on hardware.
    #[rstest]
    fn the_rule_is_the_one_that_was_validated() {
        assert_eq!(
            udev_rule(
                &selector("add", 0x10de, 0x2342, None),
                "nvgrace_gpu_vfio_pci",
                "nvgrace_gpu_vfio_pci"
            ),
            "ACTION==\"add\", SUBSYSTEM==\"pci\", ATTR{vendor}==\"0x10de\", \
             ATTR{device}==\"0x2342\", ATTR{driver_override}=\"nvgrace_gpu_vfio_pci\", \
             RUN{builtin}+=\"kmod load nvgrace_gpu_vfio_pci\", \
             RUN+=\"/etc/kata-device-provisioner/kata-device-provisioner probe %k\"\n"
        );
    }

    /// The two names are the same string for nvgrace, so nothing on that node
    /// would catch them being swapped.
    #[rstest]
    fn the_override_names_the_driver_and_the_load_names_the_module() {
        let rule = udev_rule(
            &selector("add", 0x10de, 0x2342, None),
            "some_vfio_module",
            "some-vfio-driver",
        );

        assert!(
            rule.contains(r#"ATTR{driver_override}="some-vfio-driver""#),
            "{rule}"
        );
        assert!(rule.contains("kmod load some_vfio_module"), "{rule}");
    }

    /// The rule keys on the device id rather than an address.
    #[rstest]
    fn writes_one_rule_per_device_id(host: TempDir) {
        let devices = [
            claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci"),
            claim("0019:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci"),
        ];

        persist(host.path(), &devices, &[]).unwrap();

        assert_eq!(read(&host, UDEV_RULES).lines().count(), 1);
    }

    /// Listing it would load a driver at boot no device of its own can use.
    #[rstest]
    fn names_no_vfio_pci_when_no_device_asks_for_it(host: TempDir) {
        persist(
            host.path(),
            &[claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci")],
            &[],
        )
        .unwrap();

        assert_eq!(read(&host, MODULES_LOAD), "nvgrace_gpu_vfio_pci\n");
        assert_eq!(
            read(&host, MODPROBE),
            "",
            "an ids= line here would hand the GPU to the wrong driver"
        );
    }

    /// No rule file at all, rather than an empty one.
    #[rstest]
    fn writes_no_rule_when_nothing_needs_an_override(host: TempDir) {
        persist(
            host.path(),
            &[claim("0000:65:00.0", 0x2330, "vfio_pci")],
            &[],
        )
        .unwrap();

        assert!(!host.path().join(UDEV_RULES).exists());
    }

    #[rstest]
    fn uninstall_removes_every_boot_file_and_is_idempotent(host: TempDir) {
        let devices = [
            claim("0000:65:00.0", 0x2330, "vfio_pci"),
            claim("0009:01:00.0", 0x2342, "nvgrace_gpu_vfio_pci"),
        ];
        persist(host.path(), &devices, &[]).unwrap();

        unpersist(host.path()).unwrap();
        unpersist(host.path()).unwrap();

        assert!(!host.path().join(MODULES_LOAD).exists());
        assert!(!host.path().join(MODPROBE).exists());
        assert!(!host.path().join(UDEV_RULES).exists());
        assert!(!host.path().join(PROBE).exists());
    }
    /// The address narrows the match; the ids stay, so a function that moves
    /// slot is not claimed by whatever lands at its old address.
    #[rstest]
    fn an_address_selector_keeps_the_id_match() {
        assert_eq!(
            selector("add", 0x15b3, 0x1021, Some("0000:05:00.0")),
            "ACTION==\"add\", SUBSYSTEM==\"pci\", KERNEL==\"0000:05:00.0\", \
             ATTR{vendor}==\"0x15b3\", ATTR{device}==\"0x1021\""
        );
    }

    #[rstest]
    #[case::generic("vfio_pci", "vfio-pci")]
    #[case::variant("mlx5_vfio_pci", "mlx5-vfio-pci")]
    fn management_rules_claim_only_selected_addresses(
        host: TempDir,
        #[case] module: &str,
        #[case] driver: &str,
    ) {
        let claims: Vec<_> = ["0000:05:00.0", "0000:05:00.1"]
            .into_iter()
            .map(|address| Claim {
                address: address.to_string(),
                vendor: 0x15b3,
                device: 0x1021,
                module: module.to_string(),
                driver: driver.to_string(),
                scope: Scope::Address,
            })
            .collect();
        assert_eq!(persist(host.path(), &claims, &[]).unwrap().len(), 2);
        assert!(read(&host, MODPROBE).is_empty());
        let rules = read(&host, UDEV_RULES);
        assert_eq!(rules.lines().count(), 4);
        for (index, line) in rules.lines().enumerate() {
            let address = &claims[index / 2].address;
            assert!(line.contains(&format!("KERNEL==\"{address}\"")));
            assert!(line.contains("ATTR{vendor}==\"0x15b3\""));
            assert!(line.contains("ATTR{device}==\"0x1021\""));
            assert!(line.contains(&format!("kmod load {module}")));
            assert!(line.contains(
                "RUN+=\"/etc/kata-device-provisioner/kata-device-provisioner probe %k\""
            ));
            if index % 2 == 0 {
                assert!(line.starts_with("ACTION==\"add|bind\""), "{line}");
                assert!(line.contains("ATTR{driver/unbind}"));
                assert!(line.contains(&format!("DRIVER!=\"{driver}\"")));
            } else {
                assert!(line.starts_with("ACTION==\"add\""), "{line}");
                assert!(!line.contains("unbind"));
            }
        }
    }
}
