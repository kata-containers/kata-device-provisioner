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

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use pcilibs_rs::pcie::{self, Acs, Config, Enabled, SwitchPort, ACS_DIRECT_TRANSLATED};
use pcilibs_rs::platform::{self, vendor::MELLANOX};
use pcilibs_rs::{attr_hex, is_virtual_function, Sysfs};

use crate::device::{DeviceState, Provisioning};
use crate::mode::Mode;

/// What `apply --p2p-rdma` sets up. The default is the plan of a run without
/// the flag, and every stage does nothing on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Every ACS port on the path. The registers are the ones the plan read.
    /// A port without the Direct Translated P2P capability stays in the list
    /// for the report.
    pub ports: Vec<SwitchPort>,
    /// The ConnectX functions below the ports.
    pub nics: Vec<String>,
}

impl Plan {
    /// The ports that are written. No write can add the capability to a port
    /// that lacks it.
    pub fn capable(&self) -> impl Iterator<Item = &SwitchPort> {
        self.ports
            .iter()
            .filter(|port| port.acs.supports(ACS_DIRECT_TRANSLATED))
    }

    /// Whether a capable port has the bit off. That write is a device write.
    /// The fabric fact of an earlier run is withdrawn before it.
    pub fn writes(&self) -> bool {
        self.capable()
            .any(|port| !port.acs.enabled(ACS_DIRECT_TRANSLATED))
    }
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

/// The ACS ports of every switch above `gpus`, and the ConnectX functions
/// below those ports. Reading ACS needs root.
fn plan<'a>(sysfs: &Sysfs, gpus: impl IntoIterator<Item = &'a str>) -> Result<Plan> {
    // The walks from two GPUs below one switch return the same ports. The
    // map holds one entry per address.
    let mut ports = BTreeMap::new();
    for gpu in gpus {
        let above = pcie::switch_ports(sysfs, gpu)
            .with_context(|| format!("{gpu}: find the switch ports above it"))?;
        ports.extend(above.into_iter().map(|port| (port.address.clone(), port)));
    }

    let mut nics = BTreeSet::new();
    for address in ports.keys() {
        for endpoint in pcie::endpoints(sysfs, address)? {
            if is_connectx(sysfs, &endpoint)? {
                nics.insert(endpoint);
            }
        }
    }

    Ok(Plan {
        ports: ports.into_values().collect(),
        nics: nics.into_iter().collect(),
    })
}

/// The read-only part of a run: the plan for the GPUs among `seeds`, with
/// the ATS check of every NIC on the path. A run without the flag passes no
/// seed. Its plan is the default.
pub fn preflight<'a>(
    sysfs: &Sysfs,
    seeds: impl IntoIterator<Item = &'a DeviceState>,
) -> Result<Plan> {
    let plan = plan(sysfs, gpus(seeds))?;
    verify_ats(sysfs, &plan.nics)?;

    Ok(plan)
}

fn acs(sysfs: &Sysfs, address: &str) -> Result<(Config, Acs)> {
    let config = Config::open(sysfs, address)?;
    let acs = config
        .acs()?
        .with_context(|| format!("{address}: no ACS capability"))?;

    Ok((config, acs))
}

/// The firmware setting belongs to the physical function. A VF is left out.
/// A read error fails the plan. A function skipped on a read error would get
/// no ATS check.
fn is_connectx(sysfs: &Sysfs, address: &str) -> Result<bool> {
    let dir = sysfs
        .device(address)
        .with_context(|| format!("{address}: not a PCI address"))?;
    let nic = attr_hex(&dir, "vendor")? == MELLANOX
        && platform::is_network_class(attr_hex(&dir, "class")?);

    Ok(nic && !is_virtual_function(&dir)?)
}

/// The capability is a setting in the NIC's firmware. This tool writes no NIC
/// firmware. The functions are host-owned and not in the DEVICES table. A
/// write to them has no inverse here. The operator turns the setting on and
/// reboots. The run is refused until then. A provisioned node whose NIC has
/// no ATS sends every P2P request through the root complex, and no label
/// shows that.
fn verify_ats(sysfs: &Sysfs, nics: &[String]) -> Result<()> {
    let mut without = Vec::new();
    for nic in nics {
        if Config::open(sysfs, nic)?.ats()?.is_none() {
            without.push(nic.as_str());
        }
    }
    if without.is_empty() {
        return Ok(());
    }

    let commands: Vec<String> = without
        .iter()
        .map(|nic| format!("mlxconfig -d {nic} set ATS_ENABLED=1"))
        .collect();
    bail!(
        "{} ConnectX function(s) expose no ATS capability: {}. Turn ATS_ENABLED on in their \
         firmware with MFT or mstflint, reboot the node and run again:\n  {}",
        without.len(),
        without.join(", "),
        commands.join("\n  ")
    )
}

/// The one write to a port, for `apply` and for the udev rule at boot. The
/// kernel owns the other ACS bits. `enable_acs` reads the register and writes
/// it back with the one bit added.
pub fn set_direct_translated(sysfs: &Sysfs, address: &str) -> Result<()> {
    let (config, acs) = acs(sysfs, address)?;
    // `enable_acs` refuses such a port too. Its error does not name the
    // command that writes the boot rules again.
    if !acs.supports(ACS_DIRECT_TRANSLATED) {
        bail!(
            "{address}: no Direct Translated P2P capability (ACS capability reads {:#06x}). \
             Run apply --p2p-rdma again to write the boot rules for the ports the node has now",
            acs.cap
        );
    }

    match config.enable_acs(ACS_DIRECT_TRANSLATED)? {
        Enabled::Now => println!("{address}: Direct Translated P2P on"),
        Enabled::Already => println!("{address}: Direct Translated P2P already on"),
    }

    Ok(())
}

pub fn apply(sysfs: &Sysfs, plan: &Plan) -> Result<()> {
    for port in &plan.ports {
        if port.acs.supports(ACS_DIRECT_TRANSLATED) {
            set_direct_translated(sysfs, &port.address)?;
        } else {
            println!(
                "{}: no Direct Translated P2P capability, so requests through this port go \
                 through the root complex",
                port.address
            );
        }
    }

    Ok(())
}

/// Re-reads every bit `apply` wrote and every ATS capability `preflight`
/// passed.
pub fn verify(sysfs: &Sysfs, plan: &Plan) -> Result<()> {
    for port in plan.capable() {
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
            bail!("{nic}: no ATS capability after the run. Run apply --p2p-rdma again");
        }
    }

    Ok(())
}

/// One line per port and per NIC, for `status --probe`. The plan is read in
/// this call. A port line is the state of the port at that read.
fn report<'a>(sysfs: &Sysfs, gpus: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>> {
    let plan = plan(sysfs, gpus)?;

    let mut lines = Vec::new();
    for port in &plan.ports {
        let direct = if !port.acs.supports(ACS_DIRECT_TRANSLATED) {
            "unsupported"
        } else if port.acs.enabled(ACS_DIRECT_TRANSLATED) {
            "on"
        } else {
            "off"
        };
        lines.push(format!(
            "p2p port {}  {:#06x}:{:04x}  direct-translated={direct}",
            port.address, port.vendor, port.device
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
