// Copyright (c) Kata Containers contributors
//
// SPDX-License-Identifier: Apache-2.0

//! `status --probe` against the built binary. The report lines go to stdout
//! and a report error goes to stderr, so a unit test cannot read them.

use std::fs;
use std::process::{Command, Output};

use pcilibs_rs::pcie::EXT_CAP_ACS;
use pcilibs_rs::testfs::{self, Fake};
use rstest::{fixture, rstest};

const BINARY: &str = env!("CARGO_BIN_EXE_kata-device-provisioner");
const PORT: &str = "0000:16:00.0";
const BRIDGE: (u16, u16, u32) = (0x15b3, 0x197c, 0x060400);

/// A GPU below one switch. The downstream port has ACS with the Direct
/// Translated P2P capability, and the kernel's bits are on.
#[fixture]
fn switch() -> Fake {
    let fake = testfs::fake();
    let (vendor, device, class) = BRIDGE;
    fake.add_pci_device("0000:14:02.0", vendor, device, class, None);
    fake.add_pci_device_under("0000:14:02.0", "0000:15:00.0", vendor, device, class);
    fake.add_pci_device_under("0000:15:00.0", PORT, vendor, device, class);
    fake.add_pci_device_under(PORT, "0000:17:00.0", 0x10de, 0x2330, 0x030200);
    fake.set_ext_capabilities("0000:14:02.0", &[]);
    fake.set_ext_capabilities("0000:15:00.0", &[]);
    fake.set_ext_capabilities(PORT, &[(EXT_CAP_ACS, &[0x7f, 0, 0x1d, 0])]);
    fake
}

fn status(switch: &Fake) -> Output {
    run(switch, &["status", "--probe", "--sysfs"])
}

fn run(switch: &Fake, args: &[&str]) -> Output {
    Command::new(BINARY)
        .args(args)
        .arg(switch.root())
        .output()
        .unwrap()
}

/// Plain `status` runs without root, and the ACS read needs root.
#[rstest]
fn status_without_the_probe_reads_no_p2p_path(switch: Fake) {
    let output = run(&switch, &["status", "--sysfs"]);

    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("p2p"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("p2p"));
}

#[rstest]
fn the_probe_prints_the_p2p_path_of_a_gpu(switch: Fake) {
    let output = status(&switch);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    let line = format!("p2p port {PORT}  0x15b3:197c  direct-translated=off");
    assert!(stdout.contains(&line), "{stdout}");
}

#[rstest]
fn a_port_that_cannot_be_read_is_reported_and_does_not_fail_status(switch: Fake) {
    fs::remove_file(switch.sysfs.device(PORT).unwrap().join("config")).unwrap();

    let output = status(&switch);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{output:?}");
    assert!(stderr.contains("p2p: 0000:17:00.0"), "{stderr}");
}
