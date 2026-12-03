// Copyright (c) Kata Containers contributors
//
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::device::in_scope;
use crate::device::tests::{managed_fabric_node, node, H100, NVSWITCH};
use crate::modules::tests::{add_file, host};
use crate::Cli;
use clap::Parser;
use pcilibs_rs::pcie::{EXT_CAP_ACS, EXT_CAP_ATS};
use pcilibs_rs::testfs::{self, Fake};
use rstest::{fixture, rstest};
use std::cell::RefCell;
use std::fs;
use tempfile::TempDir;

const BRIDGE: (u16, u16, u32) = (0x15b3, 0x197c, 0x060400);
const GPU_ID: (u16, u16, u32) = (0x10de, 0x2330, 0x030200);
const CONNECTX: (u16, u16, u32) = (0x15b3, 0x1025, 0x020000);

const GPU: &str = "0000:1a:00.0";
const NIC: &str = "0000:17:00.0";
const PORTS: [&str; 3] = ["0000:16:00.0", "0000:16:01.0", "0000:19:00.0"];

/// Every isolation bit and Direct Translated P2P.
const PORT_CAP: u16 = 0x7f;
/// The same port without Direct Translated P2P.
const INCAPABLE_CAP: u16 = 0x1d;
/// What the kernel enables at enumeration.
const KERNEL_CTRL: u16 = 0x1d;

fn acs_body(cap: u16, ctrl: u16) -> Vec<u8> {
    let mut body = cap.to_le_bytes().to_vec();
    body.extend(ctrl.to_le_bytes());
    body
}

fn add(fake: &Fake, parent: Option<&str>, address: &str, identity: (u16, u16, u32)) {
    let (vendor, device, class) = identity;
    match parent {
        Some(parent) => fake.add_pci_device_under(parent, address, vendor, device, class),
        None => fake.add_pci_device(address, vendor, device, class, None),
    }
}

/// A root port and a switch with two downstream ports. The NIC is below
/// the first port. A second switch is below the second port, and the GPU
/// is below that switch. Only the downstream ports have ACS.
#[fixture]
fn switch() -> Fake {
    let fake = testfs::fake();
    add(&fake, None, "0000:14:02.0", BRIDGE);
    add(&fake, Some("0000:14:02.0"), "0000:15:00.0", BRIDGE);
    add(&fake, Some("0000:15:00.0"), "0000:16:00.0", BRIDGE);
    add(&fake, Some("0000:15:00.0"), "0000:16:01.0", BRIDGE);
    add(&fake, Some("0000:16:00.0"), NIC, CONNECTX);
    add(&fake, Some("0000:16:01.0"), "0000:18:00.0", BRIDGE);
    add(&fake, Some("0000:18:00.0"), "0000:19:00.0", BRIDGE);
    add(&fake, Some("0000:19:00.0"), GPU, GPU_ID);
    for port in ["0000:14:02.0", "0000:15:00.0", "0000:18:00.0"] {
        fake.set_ext_capabilities(port, &[]);
    }
    for port in PORTS {
        fake.set_ext_capabilities(port, &[(EXT_CAP_ACS, &acs_body(PORT_CAP, KERNEL_CTRL))]);
    }
    fake.set_ext_capabilities(NIC, &[]);
    fake
}

fn without_the_capability(switch: &Fake, port: &str) {
    let body = acs_body(INCAPABLE_CAP, KERNEL_CTRL);
    switch.set_ext_capabilities(port, &[(EXT_CAP_ACS, &body)]);
}

fn expose_ats(switch: &Fake, nic: &str) {
    switch.set_ext_capabilities(nic, &[(EXT_CAP_ATS, &[0, 0, 0, 0x80])]);
}

fn ctrl(switch: &Fake, port: &str) -> u16 {
    acs(&switch.sysfs, port).unwrap().1.ctrl
}

/// A firmware with ATS off. A fn pointer captures nothing, so the write is
/// recorded in a file under the host root.
const ATS_OFF: Firmware = Firmware {
    ats: |_, _| Ok(false),
    enable_ats: |host, nic| Ok(fs::write(host.join("ats-enabled"), nic)?),
};

/// What `apply` needs to pass every check before the module load. The GPU
/// has an IOMMU group and the alias table names no variant driver.
fn bindable(switch: &Fake, host: &TempDir, proc: &Path) {
    switch.set_iommu_group(GPU, 14);
    let modules = host.path().join("lib/modules/6.8.0");
    fs::create_dir_all(&modules).unwrap();
    let alias = "alias vfio_pci:v*d*sv*sd*bc*sc*i* vfio_pci\n";
    fs::write(modules.join("modules.alias"), alias).unwrap();
    fs::create_dir_all(proc.join("sys/kernel")).unwrap();
    fs::write(proc.join("sys/kernel/osrelease"), "6.8.0\n").unwrap();
}

fn never(nic: &str) -> Result<bool> {
    panic!("{nic} exposes ATS, so its firmware is not asked");
}

#[rstest]
#[case::off(Mode::Off, true)]
#[case::on(Mode::On, false)]
#[case::devtools(Mode::DevTools, false)]
#[case::ppcie(Mode::Ppcie, false)]
fn a_confidential_mode_refuses_the_flag(#[case] mode: Mode, #[case] allowed: bool) {
    assert_eq!(verify_mode(true, mode).is_ok(), allowed);
    verify_mode(false, mode).unwrap();
}

#[rstest]
fn only_gpus_seed_a_plan(managed_fabric_node: Fake) {
    let states = node(&managed_fabric_node, &[H100, NVSWITCH]);
    assert_eq!(states.iter().filter(|s| s.is_fabric()).count(), 3);

    assert_eq!(gpus(&states).collect::<Vec<_>>(), ["0000:00:00.0"]);
}

#[rstest]
fn the_plan_is_the_switch_ports_above_the_gpu_and_the_nic_below_them(switch: Fake) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();

    let ports = PORTS.map(|address| Port {
        address: address.to_string(),
        vendor: BRIDGE.0,
        device: BRIDGE.1,
    });
    assert_eq!(plan.ports, ports);
    assert!(plan.incapable.is_empty());
    assert_eq!(plan.nics, [NIC]);
}

/// Mellanox has functions of other classes, and another vendor's NIC has
/// no such firmware setting. A VF has the ids of a NIC, and the setting
/// belongs to its physical function.
#[rstest]
fn only_mellanox_physical_network_functions_are_nics(switch: Fake) {
    let dma_controller = (0x15b3, 0xc2d5, 0x080100);
    let intel_nic = (0x8086, 0x1521, 0x020000);
    add(
        &switch,
        Some("0000:16:00.0"),
        "0000:17:00.2",
        dma_controller,
    );
    add(&switch, Some("0000:16:01.0"), "0000:18:00.1", intel_nic);
    let vf = "0000:17:00.3";
    add(&switch, Some("0000:16:00.0"), vf, CONNECTX);
    std::os::unix::fs::symlink(switch.device(NIC), switch.device(vf).join("physfn")).unwrap();

    assert_eq!(plan(&switch.sysfs, [GPU]).unwrap().nics, [NIC]);
}

#[rstest]
fn a_gpu_on_a_root_port_has_nothing_to_set(switch: Fake) {
    switch.add_pci_device("0000:65:00.0", GPU_ID.0, GPU_ID.1, GPU_ID.2, None);

    let plan = plan(&switch.sysfs, ["0000:65:00.0"]).unwrap();

    assert_eq!(plan, Plan::default());
    apply(&switch.sysfs, &plan).unwrap();
    verify(&switch.sysfs, &plan).unwrap();
    assert_eq!(ctrl(&switch, PORTS[0]), KERNEL_CTRL);
}

/// Both GPUs are below the same two switches.
#[rstest]
fn a_port_above_two_gpus_is_planned_once(switch: Fake) {
    add(&switch, Some("0000:18:00.0"), "0000:19:01.0", BRIDGE);
    add(&switch, Some("0000:19:01.0"), "0000:1b:00.0", GPU_ID);
    let body = acs_body(PORT_CAP, KERNEL_CTRL);
    switch.set_ext_capabilities("0000:19:01.0", &[(EXT_CAP_ACS, &body)]);

    let plan = plan(&switch.sysfs, [GPU, "0000:1b:00.0"]).unwrap();

    let ports: Vec<&str> = plan.ports.iter().map(|p| p.address.as_str()).collect();
    assert_eq!(ports, [PORTS[0], PORTS[1], PORTS[2], "0000:19:01.0"]);
    assert_eq!(plan.nics, [NIC]);
}

/// The NIC still needs ATS. Its requests then pass the root complex
/// without an IOMMU lookup.
#[rstest]
fn a_nic_below_a_port_without_the_capability_is_still_planned(switch: Fake) {
    without_the_capability(&switch, PORTS[0]);

    let plan = plan(&switch.sysfs, [GPU]).unwrap();

    assert_eq!(plan.incapable, [PORTS[0]]);
    assert_eq!(plan.nics, [NIC]);
}

/// The request still reaches the GPU, through the root complex, so the
/// port is reported and the run goes on.
#[rstest]
fn a_port_without_the_capability_is_planned_as_incapable_and_never_written(switch: Fake) {
    without_the_capability(&switch, PORTS[2]);
    expose_ats(&switch, NIC);

    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    apply(&switch.sysfs, &plan).unwrap();
    verify(&switch.sysfs, &plan).unwrap();

    assert_eq!(plan.incapable, [PORTS[2]]);
    assert_eq!(plan.ports.len(), 2);
    assert_eq!(ctrl(&switch, PORTS[2]), KERNEL_CTRL);
    assert_eq!(ctrl(&switch, PORTS[0]), KERNEL_CTRL | ACS_DIRECT_TRANSLATED);
}

#[rstest]
fn the_write_adds_the_bit_to_the_kernels_bits_once(switch: Fake) {
    set_direct_translated(&switch.sysfs, PORTS[0]).unwrap();
    assert_eq!(ctrl(&switch, PORTS[0]), 0x5d);

    set_direct_translated(&switch.sysfs, PORTS[0]).unwrap();
    assert_eq!(ctrl(&switch, PORTS[0]), 0x5d);
    assert_eq!(ctrl(&switch, PORTS[1]), KERNEL_CTRL);
}

#[rstest]
fn the_write_refuses_a_port_without_the_capability(switch: Fake) {
    without_the_capability(&switch, PORTS[0]);

    let err = set_direct_translated(&switch.sysfs, PORTS[0]).unwrap_err();

    assert!(err.to_string().starts_with(PORTS[0]), "{err}");
    assert_eq!(ctrl(&switch, PORTS[0]), KERNEL_CTRL);
}

#[rstest]
#[case::an_upstream_port_without_acs("0000:15:00.0", "0000:15:00.0: no ACS capability")]
#[case::not_an_address("../16", "not a PCI address")]
fn the_write_refuses_what_is_not_an_acs_port(
    switch: Fake,
    #[case] address: &str,
    #[case] reason: &str,
) {
    let err = set_direct_translated(&switch.sysfs, address).unwrap_err();

    assert!(err.to_string().contains(reason), "{err}");
}

/// The command line as `main` dispatches it. Every root is a temporary
/// directory, so the command reads and writes nothing of this machine.
fn dispatch(switch: &Fake, host: &TempDir, command: &[&str]) -> Result<()> {
    let roots = [
        ("--sysfs", switch.root().to_path_buf()),
        ("--proc", host.path().join("proc")),
        ("--dev-vfio", host.path().join("dev/vfio")),
        ("--host-root", host.path().to_path_buf()),
    ];
    let roots = roots
        .iter()
        .flat_map(|(flag, path)| [*flag, path.to_str().unwrap()]);

    crate::run(Cli::try_parse_from(command.iter().copied().chain(roots))?)
}

/// What udev does with a rule `persist` wrote: the RUN command, with `%k`
/// replaced by the port the rule matches.
#[rstest]
fn the_boot_rule_runs_the_installed_binary_and_sets_the_bit(switch: Fake, host: TempDir) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    modules::persist(host.path(), &[], &plan.ports).unwrap();
    let rules = fs::read_to_string(
        host.path()
            .join("etc/udev/rules.d/71-kata-device-provisioner.rules"),
    )
    .unwrap();

    let mut written = Vec::new();
    for rule in rules.lines() {
        let (_, kernel) = rule.split_once("KERNEL==\"").unwrap();
        let (port, _) = kernel.split_once('"').unwrap();
        let (_, run) = rule.split_once("RUN+=\"").unwrap();
        let command = run.strip_suffix('"').unwrap().replace("%k", port);
        let command: Vec<&str> = command.split(' ').collect();
        let installed = "/etc/kata-device-provisioner/kata-device-provisioner";
        assert_eq!(command[0], installed);
        assert!(host.path().join(&installed[1..]).is_file());
        assert_eq!(ctrl(&switch, port), KERNEL_CTRL);

        dispatch(&switch, &host, &command).unwrap();

        assert_eq!(ctrl(&switch, port), KERNEL_CTRL | ACS_DIRECT_TRANSLATED);
        written.push(port);
    }
    assert_eq!(written, PORTS);
}

/// A file at `etc` under the host root makes the rule write fail.
#[rstest]
fn the_port_rules_are_written_before_the_bits_are_set(switch: Fake, host: TempDir) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    let roots = crate::tests::roots(&switch, &host, &host, &host);
    add_file(&host, "/etc");

    crate::persist_then_p2p(&roots, &[], &plan).unwrap_err();
    assert_eq!(PORTS.map(|port| ctrl(&switch, port)), [KERNEL_CTRL; 3]);

    fs::remove_file(host.path().join("etc")).unwrap();
    crate::persist_then_p2p(&roots, &[], &plan).unwrap();
    let rules = fs::read_to_string(
        host.path()
            .join("etc/udev/rules.d/71-kata-device-provisioner.rules"),
    )
    .unwrap();
    for port in PORTS {
        let rule = format!("KERNEL==\"{port}\"");
        assert!(rules.contains(&rule), "{rules}");
        assert_eq!(ctrl(&switch, port), KERNEL_CTRL | ACS_DIRECT_TRANSLATED);
    }
}

/// The host root has no firmware tool and no modprobe.
#[rstest]
#[case::a_confidential_mode("on", true, false, "--p2p-rdma is refused with --mode on")]
#[case::ats_off_and_no_firmware_tool("off", true, false, "no mlxconfig or mstconfig")]
#[case::active_ats_goes_on_to_the_module_load("off", true, true, "install kmod")]
#[case::without_the_flag_no_firmware_is_read("off", false, false, "install kmod")]
fn apply_refuses_before_the_first_write(
    switch: Fake,
    host: TempDir,
    #[case] mode: &str,
    #[case] p2p_rdma: bool,
    #[case] ats: bool,
    #[case] refusal: &str,
) {
    bindable(&switch, &host, &host.path().join("proc"));
    if ats {
        expose_ats(&switch, NIC);
    }
    let mut command = vec!["kata-device-provisioner", "apply", "--mode", mode];
    command.extend(p2p_rdma.then_some("--p2p-rdma"));

    let err = dispatch(&switch, &host, &command).unwrap_err();

    assert!(format!("{err:#}").contains(refusal), "{err:#}");
    assert!(!host.path().join("etc").exists());
    assert_eq!(ctrl(&switch, PORTS[0]), KERNEL_CTRL);
}

/// The host root has no firmware tool, so a firmware query fails.
#[rstest]
fn a_run_without_the_flag_plans_nothing_and_reads_no_firmware(switch: Fake, host: TempDir) {
    let (plan, ats) = preflight(&switch.sysfs, host.path(), &[], HOST_TOOL).unwrap();

    assert_eq!(plan, Plan::default());
    assert!(ats.is_empty());
}

#[rstest]
fn the_preflight_reads_the_firmware_only_of_a_nic_without_ats(switch: Fake, host: TempDir) {
    let states = in_scope(&switch.sysfs).unwrap().devices;

    let err = preflight(&switch.sysfs, host.path(), &states, HOST_TOOL).unwrap_err();
    assert!(
        err.to_string().contains("no mlxconfig or mstconfig"),
        "{err}"
    );

    expose_ats(&switch, NIC);
    let (plan, ats) = preflight(&switch.sysfs, host.path(), &states, HOST_TOOL).unwrap();
    assert_eq!(plan.ports.len(), PORTS.len());
    assert_eq!(ats, [(NIC.to_string(), Ats::Active)]);
}

#[rstest]
fn a_nic_that_exposes_ats_is_active_and_its_firmware_is_not_asked(switch: Fake) {
    expose_ats(&switch, NIC);

    let states = ats_states(&switch.sysfs, &[NIC.to_string()], never).unwrap();

    assert_eq!(states, [(NIC.to_string(), Ats::Active)]);
}

#[rstest]
#[case::on_in_firmware(true, Ats::NextBoot)]
#[case::off_in_firmware(false, Ats::Off)]
fn a_nic_without_ats_is_what_its_firmware_says(
    switch: Fake,
    #[case] firmware: bool,
    #[case] expected: Ats,
) {
    let states = ats_states(&switch.sysfs, &[NIC.to_string()], |_| Ok(firmware)).unwrap();

    assert_eq!(states, [(NIC.to_string(), expected)]);
}

#[rstest]
fn a_firmware_that_cannot_be_read_fails_the_whole_read(switch: Fake) {
    add(&switch, Some("0000:16:00.0"), "0000:17:00.1", CONNECTX);
    switch.set_ext_capabilities("0000:17:00.1", &[]);
    let nics = plan(&switch.sysfs, [GPU]).unwrap().nics;
    assert_eq!(nics.len(), 2);

    let outcome = ats_states(&switch.sysfs, &nics, |nic| match nic {
        NIC => Ok(true),
        _ => bail!("{nic}: the query failed"),
    });

    assert!(outcome.unwrap_err().to_string().contains("0000:17:00.1"));
}

#[rstest]
fn ats_is_set_for_the_nics_that_have_it_off_and_the_run_is_refused_until_a_reboot() {
    let states = [
        ("0000:17:00.0", Ats::Active),
        ("0000:17:00.1", Ats::NextBoot),
        ("0000:27:00.0", Ats::Off),
        ("0000:27:00.1", Ats::Off),
    ]
    .map(|(nic, state)| (nic.to_string(), state));
    let enabled = RefCell::new(Vec::new());

    let err = require_ats(&states, |nic| {
        enabled.borrow_mut().push(nic.to_string());
        Ok(())
    })
    .unwrap_err()
    .to_string();

    assert_eq!(*enabled.borrow(), ["0000:27:00.0", "0000:27:00.1"]);
    assert!(
        err.contains("0000:17:00.1, 0000:27:00.0, 0000:27:00.1"),
        "{err}"
    );
    assert!(!err.contains("0000:17:00.0"), "{err}");
    assert!(err.contains("Reboot the node"), "{err}");
}

/// The NIC has ATS off in firmware. On the busy node a process has the
/// GPU's VFIO group open.
#[rstest]
#[case::a_busy_node(true, "in use by pid 4242", None)]
#[case::an_idle_node(false, "Reboot the node", Some(NIC))]
fn apply_writes_the_firmware_only_on_an_idle_node(
    switch: Fake,
    host: TempDir,
    #[case] busy: bool,
    #[case] refusal: &str,
    #[case] written: Option<&str>,
) {
    let (proc_root, dev_vfio) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    bindable(&switch, &host, proc_root.path());
    if busy {
        crate::tests::hold(&proc_root, &dev_vfio, 4242, "qemu-system-x86", "14");
    }
    let roots = crate::tests::roots(&switch, &proc_root, &dev_vfio, &host);

    let err = crate::provision(Mode::Off, false, true, &roots, ATS_OFF).unwrap_err();

    assert!(err.to_string().contains(refusal), "{err}");
    let recorded = fs::read_to_string(host.path().join("ats-enabled")).ok();
    assert_eq!(recorded.as_deref(), written);
    assert!(!host.path().join("etc").exists());
}

#[rstest]
fn active_ats_passes_without_a_firmware_write() {
    let states = [(NIC.to_string(), Ats::Active)];

    require_ats(&states, |nic| panic!("{nic} has ATS and is not written")).unwrap();
    require_ats(&[], |nic| panic!("{nic} is not in the plan")).unwrap();
}

#[rstest]
#[case::query(|host: &Path, nic: &str| firmware_ats(host, nic).map(drop))]
#[case::set(enable_firmware_ats)]
fn the_firmware_needs_a_tool_on_the_node(
    host: TempDir,
    #[case] run: fn(&Path, &str) -> Result<()>,
) {
    let err = run(host.path(), NIC).unwrap_err().to_string();

    assert!(err.contains("no mlxconfig or mstconfig in"), "{err}");
    assert!(
        err.contains("`mlxconfig -d 0000:17:00.0 set ATS_ENABLED=1`"),
        "{err}"
    );
}

#[rstest]
#[case::mft("/usr/bin/mlxconfig")]
#[case::mstflint("/usr/bin/mstconfig")]
fn the_tool_needs_the_nodes_sysfs_under_the_host_root(host: TempDir, #[case] tool: &str) {
    add_file(&host, tool);

    let err = firmware_ats(host.path(), NIC).unwrap_err().to_string();

    assert!(err.contains("/sys"), "{err}");
    assert!(err.starts_with(NIC), "{err}");
    assert!(err.contains(tool), "{err}");
}

/// Nothing is executed. Without root the chroot fails. With root the fake
/// tool has no execute permission. The error carries the command.
#[rstest]
#[case::query(|host: &Path, nic: &str| firmware_ats(host, nic).map(drop), "query ATS_ENABLED")]
#[case::set(enable_firmware_ats, "-y set ATS_ENABLED=1")]
fn the_firmware_tool_is_run_on_the_function_with_the_setting(
    host: TempDir,
    #[case] run: fn(&Path, &str) -> Result<()>,
    #[case] arguments: &str,
) {
    add_file(&host, "/usr/sbin/mstconfig");
    add_file(&host, "/usr/bin/mlxconfig");
    add_file(&host, &format!("/sys/bus/pci/devices/{NIC}/config"));

    let err = format!("{:#}", run(host.path(), NIC).unwrap_err());

    let command = format!("run host /usr/bin/mlxconfig -d {NIC} {arguments} after chroot");
    assert!(err.contains(&command), "{err}");
}

#[rstest]
#[case::off(
    "Device #1:\n\nConfigurations:          Next Boot\n        ATS_ENABLED      False(0)\n",
    Some(false)
)]
#[case::on(
    "        ATS_ENABLED                                     True(1)                          \n",
    Some(true)
)]
#[case::other_settings_only("        NUM_OF_VFS                                      0\n", None)]
#[case::default_current_and_next_boot(
    "        ATS_ENABLED      False(0)      False(0)      True(1)\n",
    Some(true)
)]
#[case::garbled("ATS_ENABLED maybe\n", None)]
fn the_query_is_read_from_the_settings_last_column(
    #[case] stdout: &str,
    #[case] expected: Option<bool>,
) {
    assert_eq!(parse_ats_query(stdout), expected);
}

#[rstest]
fn verify_fails_on_a_port_with_the_bit_off(switch: Fake) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    expose_ats(&switch, NIC);

    let err = verify(&switch.sysfs, &plan).unwrap_err().to_string();

    assert!(err.starts_with(PORTS[0]), "{err}");
    assert!(err.contains("0x001d"), "{err}");
}

#[rstest]
fn verify_fails_on_a_nic_without_ats(switch: Fake) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    apply(&switch.sysfs, &plan).unwrap();

    let err = verify(&switch.sysfs, &plan).unwrap_err().to_string();

    assert!(err.starts_with(NIC), "{err}");
    assert!(err.contains("ATS"), "{err}");
}

#[rstest]
fn verify_passes_once_the_bits_are_set_and_ats_is_exposed(switch: Fake) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    apply(&switch.sysfs, &plan).unwrap();
    expose_ats(&switch, NIC);

    verify(&switch.sysfs, &plan).unwrap();
}

/// The fabric fact is published only after the path is re-read.
#[rstest]
fn the_fabric_fact_is_not_published_while_a_port_bit_is_off(switch: Fake, host: TempDir) {
    let plan = plan(&switch.sysfs, [GPU]).unwrap();
    expose_ats(&switch, NIC);
    let roots = crate::tests::roots(&switch, &host, &host, &host);
    let fabric = crate::fabric::Destination::ServiceVm;

    let err = crate::verify_and_publish(&roots, Mode::Off, &[], fabric, &plan).unwrap_err();
    assert!(
        err.to_string().contains("Direct Translated P2P is off"),
        "{err}"
    );
    assert!(!crate::nfd::file(host.path()).exists());

    apply(&switch.sysfs, &plan).unwrap();
    crate::verify_and_publish(&roots, Mode::Off, &[], fabric, &plan).unwrap();
    assert!(crate::nfd::file(host.path()).exists());
}

#[rstest]
fn status_reports_a_line_per_port_and_nic(switch: Fake) {
    without_the_capability(&switch, PORTS[1]);
    assert_eq!(
        report(&switch.sysfs, [GPU]).unwrap(),
        [
            "p2p port 0000:16:00.0  0x15b3:197c  direct-translated=off",
            "p2p port 0000:16:01.0  0x15b3:197c  direct-translated=unsupported",
            "p2p port 0000:19:00.0  0x15b3:197c  direct-translated=off",
            "p2p nic  0000:17:00.0  ats=absent",
        ]
    );

    apply(&switch.sysfs, &plan(&switch.sysfs, [GPU]).unwrap()).unwrap();
    switch.set_ext_capabilities(NIC, &[(EXT_CAP_ATS, &[0, 0, 0, 0])]);
    assert_eq!(
        report(&switch.sysfs, [GPU]).unwrap(),
        [
            "p2p port 0000:16:00.0  0x15b3:197c  direct-translated=on",
            "p2p port 0000:16:01.0  0x15b3:197c  direct-translated=unsupported",
            "p2p port 0000:19:00.0  0x15b3:197c  direct-translated=on",
            "p2p nic  0000:17:00.0  ats=exposed",
        ]
    );

    expose_ats(&switch, NIC);
    assert_eq!(
        report(&switch.sysfs, [GPU]).unwrap()[3],
        "p2p nic  0000:17:00.0  ats=enabled"
    );
}
