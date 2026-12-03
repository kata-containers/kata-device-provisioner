// Copyright (c) Kata Containers contributors
//
// SPDX-License-Identifier: Apache-2.0

//! The PCIe path GPUDirect RDMA takes between a passthrough GPU and the
//! ConnectX NIC beside it (HGX guide 19.0, sections 2.6 and 2.7). The path
//! has two parts. ATS is a setting in the NIC's firmware. With ATS on, the
//! NIC sends requests whose addresses it has already translated. Direct
//! Translated P2P is an ACS bit on a switch downstream port. With the bit on,
//! the switch forwards such a request to the GPU. With the bit off, the
//! switch sends the request to the root complex first.
//!
//! Passthrough needs neither part. The kernel sets the ACS bits that isolate
//! IOMMU groups, and a NIC without ATS reaches a GPU through the root
//! complex. `apply --p2p-rdma` sets up the path that stays inside the switch.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{bail, Context, Result};
use pcilibs_rs::pcie::{self, Acs, Config, ACS_DIRECT_TRANSLATED};
use pcilibs_rs::platform::vendor::MELLANOX;
use pcilibs_rs::{attr_hex, Sysfs};

use crate::device::{DeviceState, Provisioning};
use crate::mode::Mode;
use crate::modules;

/// The base class of a network controller.
const CLASS_NETWORK: u32 = 0x02;

/// mlxconfig is part of MFT and mstconfig is part of mstflint. They take the
/// same arguments. Both reach the firmware through the function's
/// configuration space, so the function needs no driver.
const FIRMWARE_TOOLS: &[&str] = &["mlxconfig", "mstconfig"];

/// The name of the firmware setting in both tools.
const ATS_SETTING: &str = "ATS_ENABLED";

/// A switch downstream port that has the Direct Translated P2P capability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub address: String,
    pub vendor: u16,
    pub device: u16,
}

/// What `apply --p2p-rdma` sets up. The default is the plan of a run without
/// the flag, and every stage does nothing on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub ports: Vec<Port>,
    /// ACS ports without the capability. No write can add it, so they are
    /// reported and never written.
    pub incapable: Vec<String>,
    /// The ConnectX functions below the ports.
    pub nics: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ats {
    /// The function exposes the ATS capability now.
    Active,
    /// The firmware has the setting on, and the capability appears after a
    /// reboot.
    NextBoot,
    /// The firmware has the setting off.
    Off,
}

/// With ATS a NIC marks the addresses in its requests as translated, and the
/// root complex forwards such a request without an IOMMU lookup. A
/// confidential VM does not grant a device that before TDISP.
pub fn verify_mode(p2p_rdma: bool, mode: Mode) -> Result<()> {
    if p2p_rdma && mode.cc_ready() {
        bail!(
            "--p2p-rdma is refused with --mode {mode}: with ATS the root complex forwards a \
             NIC's requests without an IOMMU lookup, and a confidential VM does not grant a \
             device that before TDISP. Run with --mode off, or without --p2p-rdma"
        );
    }

    Ok(())
}

/// The addresses a plan starts from. GPUDirect RDMA is between a GPU and a
/// NIC, so an NVSwitch chip and a fabric management function are left out.
fn gpus<'a>(states: impl IntoIterator<Item = &'a DeviceState>) -> impl Iterator<Item = &'a str> {
    states
        .into_iter()
        .filter(|state| state.provisioning() == Some(Provisioning::NvidiaInBandCc))
        .map(|state| state.address.as_str())
}

/// The ACS downstream ports of every switch above `gpus`, and the ConnectX
/// functions below those ports. Reading ACS needs root.
fn plan<'a>(sysfs: &Sysfs, gpus: impl IntoIterator<Item = &'a str>) -> Result<Plan> {
    let mut addresses = BTreeSet::new();
    for gpu in gpus {
        addresses.extend(
            pcie::switch_ports(sysfs, gpu)
                .with_context(|| format!("{gpu}: find the switch ports above it"))?,
        );
    }

    let mut plan = Plan::default();
    let mut nics = BTreeSet::new();
    for address in addresses {
        nics.extend(
            pcie::endpoints(sysfs, &address)?
                .into_iter()
                .filter(|endpoint| is_connectx(sysfs, endpoint)),
        );
        let (_, acs) = acs(sysfs, &address)?;
        if !acs.supports(ACS_DIRECT_TRANSLATED) {
            plan.incapable.push(address);
            continue;
        }
        let (vendor, device) = ids(sysfs, &address)?;
        plan.ports.push(Port {
            address,
            vendor,
            device,
        });
    }
    plan.nics = nics.into_iter().collect();

    Ok(plan)
}

/// The firmware read and the firmware write of a run. The node's tool runs
/// under a chroot, which needs root, so a test passes its own pair.
#[derive(Clone, Copy)]
pub struct Firmware {
    pub ats: fn(&Path, &str) -> Result<bool>,
    pub enable_ats: fn(&Path, &str) -> Result<()>,
}

pub const HOST_TOOL: Firmware = Firmware {
    ats: firmware_ats,
    enable_ats: enable_firmware_ats,
};

/// The read-only part of a run: the plan for the GPUs among `seeds`, and the
/// ATS state of its NICs. A run without the flag passes no seed, so its plan
/// is the default and no firmware is read.
pub fn preflight<'a>(
    sysfs: &Sysfs,
    host_root: &Path,
    seeds: impl IntoIterator<Item = &'a DeviceState>,
    firmware: Firmware,
) -> Result<(Plan, Vec<(String, Ats)>)> {
    let plan = plan(sysfs, gpus(seeds))?;
    let ats = ats_states(sysfs, &plan.nics, |nic| (firmware.ats)(host_root, nic))?;

    Ok((plan, ats))
}

fn acs(sysfs: &Sysfs, address: &str) -> Result<(Config, Acs)> {
    let config = Config::open(sysfs, address)?;
    let acs = config
        .acs()?
        .with_context(|| format!("{address}: no ACS capability"))?;

    Ok((config, acs))
}

fn ids(sysfs: &Sysfs, address: &str) -> Result<(u16, u16)> {
    let dir = sysfs
        .device(address)
        .with_context(|| format!("{address}: not a PCI address"))?;
    let id = |name: &str| -> Result<u16> {
        let value = attr_hex(&dir, name)?;
        u16::try_from(value)
            .with_context(|| format!("{address}: {name} {value:#x} does not fit 16 bits"))
    };

    Ok((id("vendor")?, id("device")?))
}

/// The firmware setting belongs to the physical function. A VF has a `physfn`
/// link and is left out.
fn is_connectx(sysfs: &Sysfs, address: &str) -> bool {
    let Some(dir) = sysfs.device(address) else {
        return false;
    };
    attr_hex(&dir, "vendor").is_ok_and(|vendor| vendor == MELLANOX)
        && attr_hex(&dir, "class").is_ok_and(|class| class >> 16 == CLASS_NETWORK)
        && dir.join("physfn").symlink_metadata().is_err()
}

/// Read-only, so it runs with the other checks before the first write. A NIC
/// that exposes the capability is not looked up in firmware, so a node whose
/// NICs all have ATS needs no firmware tool.
fn ats_states(
    sysfs: &Sysfs,
    nics: &[String],
    firmware: impl Fn(&str) -> Result<bool>,
) -> Result<Vec<(String, Ats)>> {
    nics.iter()
        .map(|nic| {
            let state = if Config::open(sysfs, nic)?.ats()?.is_some() {
                Ats::Active
            } else if firmware(nic)? {
                Ats::NextBoot
            } else {
                Ats::Off
            };
            Ok((nic.clone(), state))
        })
        .collect()
}

/// The firmware write of a run, so the caller runs it after the idle check.
/// The firmware applies the setting at the next boot, and the run is refused
/// until then. A provisioned node whose NIC has no ATS sends every P2P request
/// through the root complex, and no label shows that.
pub fn require_ats(states: &[(String, Ats)], enable: impl Fn(&str) -> Result<()>) -> Result<()> {
    for (nic, _) in states.iter().filter(|(_, state)| *state == Ats::Off) {
        enable(nic)?;
        println!("{nic}: ATS set in firmware");
    }

    let pending: Vec<&str> = states
        .iter()
        .filter(|(_, state)| *state != Ats::Active)
        .map(|(nic, _)| nic.as_str())
        .collect();
    if !pending.is_empty() {
        bail!(
            "ATS is set in the firmware of {} ConnectX function(s) and is active only after a \
             reboot: {}. Reboot the node and run again",
            pending.len(),
            pending.join(", ")
        );
    }

    Ok(())
}

/// The tool reads the function through the `/sys` it finds after the chroot,
/// so the host root has to contain the node's sysfs.
fn firmware_tool(host_root: &Path, nic: &str) -> Result<String> {
    let tool = modules::find_host_program(
        host_root,
        FIRMWARE_TOOLS,
        &format!(
            "install MFT (mlxconfig) or mstflint (mstconfig) on the node and run again, or run \
             `mlxconfig -d {nic} set {ATS_SETTING}=1` yourself and reboot the node"
        ),
    )?;
    let config = Sysfs::new(&host_root.join("sys"))
        .device(nic)
        .with_context(|| format!("{nic}: not a PCI address"))?
        .join("config");
    if !config.is_file() {
        bail!(
            "{nic}: {} does not exist, and {tool} reads the function through it. Mount the \
             node's /sys under the host root",
            config.display()
        );
    }

    Ok(tool)
}

/// Whether the firmware has the setting on for the next boot.
fn firmware_ats(host_root: &Path, nic: &str) -> Result<bool> {
    let tool = firmware_tool(host_root, nic)?;
    let stdout = modules::run_host(host_root, &tool, &["-d", nic, "query", ATS_SETTING])?;

    parse_ats_query(&stdout)
        .with_context(|| format!("{nic}: {tool} printed no {ATS_SETTING} value"))
}

/// The tool asks for confirmation on its terminal. A Job has none, so `-y`
/// answers the question.
fn enable_firmware_ats(host_root: &Path, nic: &str) -> Result<()> {
    let tool = firmware_tool(host_root, nic)?;
    let setting = format!("{ATS_SETTING}=1");
    modules::run_host(host_root, &tool, &["-d", nic, "-y", "set", &setting])?;

    Ok(())
}

/// The query prints one line per setting. The last field is the value for the
/// next boot, as `False(0)` or `True(1)`.
fn parse_ats_query(stdout: &str) -> Option<bool> {
    stdout
        .lines()
        .map(str::split_whitespace)
        .find_map(|mut fields| (fields.next() == Some(ATS_SETTING)).then(|| fields.last())?)
        .and_then(|value| {
            let (_, digit) = value.split_once('(')?;
            digit.strip_suffix(')')?.parse::<u8>().ok()
        })
        .map(|value| value != 0)
}

/// The one write to a port, for `apply` and for the udev rule at boot. The
/// kernel owns the other ACS bits, so the write keeps them.
pub fn set_direct_translated(sysfs: &Sysfs, address: &str) -> Result<()> {
    let (config, acs) = acs(sysfs, address)?;
    if !acs.supports(ACS_DIRECT_TRANSLATED) {
        bail!(
            "{address}: no Direct Translated P2P capability (ACS capability reads {:#06x}). \
             Run apply --p2p-rdma again to write the boot rules for the ports the node has now",
            acs.cap
        );
    }
    if acs.enabled(ACS_DIRECT_TRANSLATED) {
        println!("{address}: Direct Translated P2P already on");
        return Ok(());
    }

    config.set_acs_ctrl(&acs, acs.ctrl | ACS_DIRECT_TRANSLATED)?;
    println!("{address}: Direct Translated P2P on");

    Ok(())
}

pub fn apply(sysfs: &Sysfs, plan: &Plan) -> Result<()> {
    for port in &plan.ports {
        set_direct_translated(sysfs, &port.address)?;
    }
    for address in &plan.incapable {
        println!(
            "{address}: no Direct Translated P2P capability, so requests through this port go \
             through the root complex"
        );
    }

    Ok(())
}

/// Re-reads every bit `apply` wrote and every ATS capability `require_ats`
/// passed.
pub fn verify(sysfs: &Sysfs, plan: &Plan) -> Result<()> {
    for port in &plan.ports {
        let (_, acs) = acs(sysfs, &port.address)?;
        if !acs.enabled(ACS_DIRECT_TRANSLATED) {
            bail!(
                "{}: Direct Translated P2P is off after the write (ACS control reads {:#06x}). \
                 Run apply --p2p-rdma again",
                port.address,
                acs.ctrl
            );
        }
    }
    for nic in &plan.nics {
        if Config::open(sysfs, nic)?.ats()?.is_none() {
            bail!("{nic}: no ATS capability. Reboot the node and run apply --p2p-rdma again");
        }
    }

    Ok(())
}

/// One line per port and per NIC, for `status --probe`.
fn report<'a>(sysfs: &Sysfs, gpus: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>> {
    let plan = plan(sysfs, gpus)?;

    let mut ports = Vec::new();
    for port in &plan.ports {
        let (_, acs) = acs(sysfs, &port.address)?;
        let direct = if acs.enabled(ACS_DIRECT_TRANSLATED) {
            "on"
        } else {
            "off"
        };
        ports.push((port.address.as_str(), direct));
    }
    ports.extend(
        plan.incapable
            .iter()
            .map(|port| (port.as_str(), "unsupported")),
    );
    ports.sort();

    let mut lines = Vec::new();
    for (address, direct) in ports {
        let (vendor, device) = ids(sysfs, address)?;
        lines.push(format!(
            "p2p port {address}  {vendor:#06x}:{device:04x}  direct-translated={direct}"
        ));
    }
    for nic in &plan.nics {
        let ats = match Config::open(sysfs, nic)?.ats()? {
            Some(ats) if ats.enabled() => "enabled",
            Some(_) => "exposed",
            None => "absent",
        };
        lines.push(format!("p2p nic  {nic}  ats={ats}"));
    }

    Ok(lines)
}

/// `status --probe` already needs root, and so does a read of extended
/// configuration space. An error does not fail `status`. The device lines are
/// already printed, and the error names what could not be read.
pub fn print_report(sysfs: &Sysfs, states: &[DeviceState]) {
    match report(sysfs, gpus(states)) {
        Ok(lines) => lines.iter().for_each(|line| println!("{line}")),
        Err(err) => eprintln!("p2p: {err:#}"),
    }
}

#[cfg(test)]
mod tests;
