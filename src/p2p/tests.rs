// Copyright (c) Kata Containers contributors
//
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::device::in_scope;
use crate::device::tests::{managed_fabric_node, node, H100, NVSWITCH};
use crate::modules;
use crate::modules::tests::{add_file, host};
use crate::Cli;
use clap::Parser;
use pcilibs_rs::pcie::ATS_ENABLE;
use pcilibs_rs::testfs::switch_path::{
    DOWNSTREAM_PORTS as PORTS, GPU, GPU_ID, KERNEL_ACS_CTRL as KERNEL_CTRL, NIC,
    NIC_ID as CONNECTX, PORT_ACS_CAP as PORT_CAP, PORT_ID as BRIDGE,
};
use pcilibs_rs::testfs::{self, Fake};
use rstest::{fixture, rstest};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// A port without Direct Translated P2P.
const INCAPABLE_CAP: u16 = 0x1d;

fn add(fake: &Fake, parent: Option<&str>, address: &str, identity: (u16, u16, u32)) {
    let (vendor, device, class) = identity;
    match parent {
        Some(parent) => fake.add_pci_device_under(parent, address, vendor, device, class),
        None => fake.add_pci_device(address, vendor, device, class, None),
    }
}

/// The tree of [`testfs::switch_path`].
#[fixture]
fn switch() -> Fake {
    let fake = testfs::fake();
    fake.add_switch_path();
    fake
}

fn without_the_capability(switch: &Fake, port: &str) {
    switch.set_acs(port, INCAPABLE_CAP, KERNEL_CTRL);
}

fn expose_ats(switch: &Fake, nic: &str) {
    switch.set_ats(nic, ATS_ENABLE);
}

fn addresses<'a>(ports: impl IntoIterator<Item = &'a SwitchPort>) -> Vec<&'a str> {
    ports
        .into_iter()
        .map(|port| port.address.as_str())
        .collect()
}

fn ctrl(switch: &Fake, port: &str) -> u16 {
    acs(&switch.sysfs, port).unwrap().1.ctrl
}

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

    assert_eq!(addresses(&plan.ports), PORTS);
    let (vendor, device, _) = BRIDGE;
    assert_eq!(
        (plan.ports[0].vendor, plan.ports[0].device),
        (vendor, device)
    );
    assert_eq!(addresses(plan.capable()), PORTS);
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
    switch.set_physfn(vf, NIC);

    assert_eq!(plan(&switch.sysfs, [GPU]).unwrap().nics, [NIC]);
}

/// An endpoint that cannot be read is not skipped as another vendor's
/// device.
#[rstest]
#[case::vendor("vendor")]
#[case::class("class")]
fn an_endpoint_that_cannot_be_read_fails_the_plan(switch: Fake, #[case] attribute: &str) {
    fs::remove_file(switch.device(NIC).join(attribute)).unwrap();

    let err = plan(&switch.sysfs, [GPU]).unwrap_err();

    let file = format!("{NIC}/{attribute}");
    assert!(format!("{err:#}").contains(&file), "{err:#}");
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
    switch.set_acs("0000:19:01.0", PORT_CAP, KERNEL_CTRL);

    let plan = plan(&switch.sysfs, [GPU, "0000:1b:00.0"]).unwrap();

    assert_eq!(
        addresses(&plan.ports),
        [PORTS[0], PORTS[1], PORTS[2], "0000:19:01.0"]
    );
    assert_eq!(plan.nics, [NIC]);
}

/// The NIC still needs ATS. Its requests then pass the root complex
/// without an IOMMU lookup.
#[rstest]
fn a_nic_below_a_port_without_the_capability_is_still_planned(switch: Fake) {
    without_the_capability(&switch, PORTS[0]);

    let plan = plan(&switch.sysfs, [GPU]).unwrap();

    assert_eq!(addresses(&plan.ports), PORTS);
    assert_eq!(addresses(plan.capable()), PORTS[1..]);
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

    assert_eq!(addresses(&plan.ports), PORTS);
    assert_eq!(addresses(plan.capable()), PORTS[..2]);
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
    assert!(
        err.to_string().contains("Run apply --p2p-rdma again"),
        "{err}"
    );
    assert_eq!(ctrl(&switch, PORTS[0]), KERNEL_CTRL);
}

/// The command of a rule for such a port fails at every boot.
#[rstest]
fn a_port_without_the_capability_gets_no_boot_rule(switch: Fake, host: TempDir) {
    without_the_capability(&switch, PORTS[0]);
    let plan = plan(&switch.sysfs, [GPU]).unwrap();

    crate::persist(host.path(), &[], plan.capable()).unwrap();

    let rules = fs::read_to_string(
        host.path()
            .join("etc/udev/rules.d/71-kata-device-provisioner.rules"),
    )
    .unwrap();
    assert!(!rules.contains(PORTS[0]), "{rules}");
    assert!(rules.contains(PORTS[1]), "{rules}");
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
    modules::persist(host.path(), &[], plan.capable()).unwrap();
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

/// The host root has no modprobe. A run without the flag reaches the module
/// load with the NIC unchecked.
#[rstest]
#[case::a_confidential_mode("on", true, "--p2p-rdma is refused with --mode on")]
#[case::a_nic_without_ats("off", true, "mlxconfig -d 0000:17:00.0 set ATS_ENABLED=1")]
#[case::without_the_flag_no_nic_is_checked("off", false, "install kmod")]
fn apply_refuses_before_the_first_write(
    switch: Fake,
    host: TempDir,
    #[case] mode: &str,
    #[case] p2p_rdma: bool,
    #[case] refusal: &str,
) {
    bindable(&switch, &host, &host.path().join("proc"));
    let mut command = vec!["kata-device-provisioner", "apply", "--mode", mode];
    command.extend(p2p_rdma.then_some("--p2p-rdma"));

    let err = dispatch(&switch, &host, &command).unwrap_err();

    assert!(format!("{err:#}").contains(refusal), "{err:#}");
    assert!(!host.path().join("etc").exists());
    assert_eq!(ctrl(&switch, PORTS[0]), KERNEL_CTRL);
}

/// The GPU is on `vfio-pci` in mode off. A run in mode off changes neither
/// its binding nor its mode.
fn converged(switch: &Fake) {
    let (vendor, device, class) = GPU_ID;
    switch.add_mappable_device(GPU, vendor, device, class, 16 << 20);
    let booted = pcilibs_rs::cc::chip_for(device).unwrap().boot_complete;
    switch.set_register(GPU, u64::from(booted), 0xff);
    switch.add_module("vfio_pci", "vfio-pci");
    switch.add_device(GPU, Some("vfio-pci"));
}

fn leave_every_bit_off(_: &Fake) {}

fn set_every_bit(switch: &Fake) {
    apply(&switch.sysfs, &plan(&switch.sysfs, [GPU]).unwrap()).unwrap();
}

fn set_the_bit_of_two_ports_of_three(switch: &Fake) {
    for port in [PORTS[0], PORTS[2]] {
        set_direct_translated(&switch.sysfs, port).unwrap();
    }
}

/// No write adds the capability to such a port. Its bit stays off.
fn set_every_bit_but_the_one_of_an_incapable_port(switch: &Fake) {
    without_the_capability(switch, PORTS[0]);
    set_every_bit(switch);
}

/// A port write is a device write. The host root has no modprobe. The run
/// fails at the module load. The module load is after the withdrawal.
#[rstest]
#[case::a_port_needs_the_bit(leave_every_bit_off, false)]
#[case::one_port_of_three_needs_the_bit(set_the_bit_of_two_ports_of_three, false)]
#[case::every_bit_is_on(set_every_bit, true)]
#[case::only_an_incapable_port_has_the_bit_off(
    set_every_bit_but_the_one_of_an_incapable_port,
    true
)]
fn the_fabric_fact_of_an_earlier_run_is_withdrawn_before_a_port_write(
    switch: Fake,
    host: TempDir,
    #[case] ports: fn(&Fake),
    #[case] kept: bool,
) {
    let (proc_root, dev_vfio) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    bindable(&switch, &host, proc_root.path());
    converged(&switch);
    expose_ats(&switch, NIC);
    ports(&switch);
    let roots = crate::tests::roots(&switch, &proc_root, &dev_vfio, &host);
    crate::nfd::publish(host.path()).unwrap();

    let err = crate::provision(Mode::Off, false, true, &roots).unwrap_err();

    assert!(format!("{err:#}").contains("install kmod"), "{err:#}");
    assert_eq!(crate::nfd::file(host.path()).exists(), kept);
}

#[rstest]
fn a_run_without_the_flag_plans_nothing(switch: Fake) {
    assert_eq!(preflight(&switch.sysfs, &[]).unwrap(), Plan::default());
}

/// The setting is the operator's. The error carries the command.
#[rstest]
fn a_nic_without_ats_refuses_the_run_with_the_command(switch: Fake) {
    add(&switch, Some("0000:16:00.0"), "0000:17:00.1", CONNECTX);
    switch.set_ext_capabilities("0000:17:00.1", &[]);
    let states = in_scope(&switch.sysfs).unwrap().devices;

    let err = preflight(&switch.sysfs, &states).unwrap_err().to_string();

    assert!(
        err.starts_with("2 ConnectX function(s) expose no ATS capability"),
        "{err}"
    );
    assert!(
        err.contains("mlxconfig -d 0000:17:00.0 set ATS_ENABLED=1"),
        "{err}"
    );
    assert!(
        err.contains("mlxconfig -d 0000:17:00.1 set ATS_ENABLED=1"),
        "{err}"
    );
    assert!(err.contains("reboot the node"), "{err}");

    expose_ats(&switch, NIC);
    expose_ats(&switch, "0000:17:00.1");
    let plan = preflight(&switch.sysfs, &states).unwrap();
    assert_eq!(addresses(&plan.ports), PORTS);
    assert_eq!(plan.nics, [NIC, "0000:17:00.1"]);
}

/// The ATS check is a read. It runs with the other reads, before the idle
/// check.
#[rstest]
fn a_nic_without_ats_is_refused_before_the_idle_check(switch: Fake, host: TempDir) {
    let (proc_root, dev_vfio) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    bindable(&switch, &host, proc_root.path());
    crate::tests::hold(&proc_root, &dev_vfio, 4242, "qemu-system-x86", "14");
    let roots = crate::tests::roots(&switch, &proc_root, &dev_vfio, &host);

    let err = crate::provision(Mode::Off, false, true, &roots).unwrap_err();

    assert!(err.to_string().contains("ATS_ENABLED=1"), "{err}");
    assert!(!err.to_string().contains("in use"), "{err}");
    assert!(!host.path().join("etc").exists());
}

/// A port write that fails must leave no GPU reset and nothing bound. The
/// module load is the first stage that binds. The host root has a modprobe.
/// Its chroot fails without root with a message that names it.
#[rstest]
fn a_failed_port_write_happens_before_the_module_load(switch: Fake, host: TempDir) {
    bindable(&switch, &host, &host.path().join("proc"));
    expose_ats(&switch, NIC);
    add_file(&host, "/usr/sbin/modprobe");
    let config = switch.device(PORTS[0]).join("config");
    let mut permissions = fs::metadata(&config).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&config, permissions).unwrap();
    if fs::OpenOptions::new().write(true).open(&config).is_ok() {
        return; // root ignores the mode bits
    }

    let err = dispatch(
        &switch,
        &host,
        &[
            "kata-device-provisioner",
            "apply",
            "--mode",
            "off",
            "--p2p-rdma",
        ],
    )
    .unwrap_err();

    let err = format!("{err:#}");
    assert!(err.contains("write config space"), "{err}");
    assert!(!err.contains("modprobe"), "{err}");
}

/// The host root has no modprobe. The run fails at the module load. The
/// bits are on by then.
#[rstest]
fn the_port_bits_are_written_before_the_module_load(switch: Fake, host: TempDir) {
    bindable(&switch, &host, &host.path().join("proc"));
    expose_ats(&switch, NIC);

    let err = dispatch(
        &switch,
        &host,
        &[
            "kata-device-provisioner",
            "apply",
            "--mode",
            "off",
            "--p2p-rdma",
        ],
    )
    .unwrap_err();

    assert!(format!("{err:#}").contains("install kmod"), "{err:#}");
    assert_eq!(
        PORTS.map(|port| ctrl(&switch, port)),
        [KERNEL_CTRL | ACS_DIRECT_TRANSLATED; 3]
    );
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
    switch.set_ats(NIC, 0);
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
