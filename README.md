# kata-device-provisioner

Puts a node's passthrough devices into the state a Kata GPU workload expects —
confidential computing mode set, VFIO-bound, node labelled — and then exits.

It is the mutating half of the pair whose read-only half is
[kata-device-plugin](https://github.com/kata-containers/kata-device-plugin):
the provisioner *configures* the hardware, the plugin *declares* it. Together
they replace the NVIDIA GPU Operator operands (`nvidia-cc-manager`,
`nvidia-vfio-manager`, `nvidia-sandbox-device-plugin`) for Kata nodes.

## Why it exists

Today a Kata GPU node needs the GPU Operator for three things: set CC mode,
bind GPUs to `vfio-pci`, advertise them to the kubelet. The last one is
kata-device-plugin. This component covers the first two, in the same shape
kata-deploy uses to install Kata: a short-lived per-node Job, no always-on
privileged DaemonSet.

## What it does

```text
host-check -> discover -> resolve vfio drivers -> verify idle
           -> load vfio modules -> set CC mode -> reset
           -> write boot config -> bind -> verify
```

Each stage is idempotent and the whole run converges: a node already in the
desired state is a no-op.

The two changes it makes have different lifetimes, and the design turns on it.
CC mode lives in the GPU's EEPROM and survives reboots and power cycles. A VFIO
binding is kernel runtime state and does not survive anything. So the Job's real
product is persistent node configuration — it writes the node's own boot
configuration, and binds immediately as well so the node is usable without
waiting for a reboot:

```text
/etc/modules-load.d/kata-device-provisioner.conf   vfio-pci
/etc/modprobe.d/kata-device-provisioner.conf       options vfio-pci ids=10de:2330,10de:22a3
/etc/udev/rules.d/71-kata-device-provisioner.rules for anything needing driver_override,
                                                   and the --p2p-rdma port bit
/etc/kata-device-provisioner/kata-device-provisioner this binary, which those rules run
```

That is the whole mechanism. No service runs at boot and nothing is ordered
against the kubelet: `vfio-pci` is handed the ids as it loads, which is before
any other driver on the root filesystem has looked at those devices. An
initramfs that carries a host GPU driver, or that predates the provisioning
run, is not covered: regenerate it after removing the driver, and the boot
configuration takes effect inside it as well.

Which module a device needs is read from the running kernel's `modules.alias`
rather than decided here, so a Grace GPU gets `nvgrace_gpu_vfio_pci` and the
GPU beside it gets plain `vfio-pci` without either being named in this tree.
The variant drivers match on nothing but `driver_override`, which no modprobe
file can write, so those devices are carried by the udev rule instead.

`apply --mode off --bind-fabric` binds the NVSwitch fabric as well, for a
ServiceVM: the switch chips on an Hx00 board, the management ConnectX PFs on a
Bx00 or Rx00 board. The device plugin advertises that fabric as one
`nvidia.com/nvswitch-fabric` device only once all of it is bound, so a run that
would bind part of it is refused before any GPU mode changes, and a fabric
no run requests stays on the host whole. Stop the host's fabric manager and
unbind its management PFs first; a target another driver holds is refused. The
chart passes the flag for a profile that sets `bindFabric: true`.

`apply --mode off --p2p-rdma` also sets up the PCIe path GPUDirect RDMA uses
between a passthrough GPU and the ConnectX NIC behind the same switch. A run
that finds a ConnectX without ATS fails and prints the `mlxconfig` command
that turns it on in the firmware. The run after the reboot passes. The
mechanism and the reasons are in
[ARCHITECTURE.md](ARCHITECTURE.md#the-gpudirect-rdma-path).

After `verify`, a run that bound the fabric for a ServiceVM publishes
`kata.feature.node.kubernetes.io/managed-fabric=true` through NFD's `local`
source, as a root-owned, world-readable file at
`/etc/kubernetes/node-feature-discovery/features.d/kata-device-provisioner`;
no raw VPD is published, and `uninstall` removes the file. When the fact is
withdrawn and why PPCIE publishes none is in
[ARCHITECTURE.md](ARCHITECTURE.md).

Keep the `local` source and its read-only `features.d` mount enabled in NFD.
The label is a selection hint for a ServiceVM DaemonSet's nodeSelector; the
kubelet's `nvidia.com/nvswitch-fabric` allocatable is the live fact. It is
output, so a profile cannot select on it: candidate labels select the first
run. Reprovision after hardware or PCI address changes; the dispatcher still
gates workload admission on Job success, not on this label.

The work is driverless. CC mode is set in-band over BAR0 and the FSP mailbox
via [`pcilibs_rs::cc`](https://github.com/kata-containers/pcilibs-rs), so the NVIDIA
kernel driver never has to be present, and PCI/VFIO truth is read from sysfs
via [`pcilibs-rs`](https://github.com/kata-containers/pcilibs-rs) — the same
crate the device plugin uses to classify what it advertises.

Which devices are in scope is one compile-time table keyed on PCI identity, so
supporting another accelerator is one row. The management ConnectX PFs of an
HGX Bx00 or Rx00 baseboard are the one row identity alone cannot admit: the
node's data-path NICs share it, so the row takes only the functions pcilibs-rs
names as the fabric by their VPD role, and an ordinary NIC is never touched.
Reading VPD may need root, so `status` may too, even without `--probe`. There
is no vendor abstraction on purpose: TDISP devices (AMD SEV-TIO, Intel TDX
Connect) are attested and locked to a VM at bind time by the platform, so they
need no node-level mode at all — see [ARCHITECTURE.md](ARCHITECTURE.md).

## What it does not do

- It is not a controller. There is no reconcile loop, no watch, no CRD.
  A mode change is a `helm upgrade`, not a label edit picked up by a daemon.
- It does not run in the workload cluster's steady state. Privileged
  containers exist only while a node is being provisioned.
- It does not talk to Kubernetes. No client, no RBAC, no ServiceAccount token —
  node selection, pacing and labelling belong to
  [`k8s-job-dispatcher`](https://github.com/kata-containers/k8s-job-dispatcher),
  which does that API work from a single unprivileged pod.
- It does not advertise devices to the kubelet. That is kata-device-plugin.
- It does not install Kata. That is kata-deploy.

## Running it

The binary acts on the node it runs on.

```sh
cargo build --release

kata-device-provisioner status           # devices this node would provision
kata-device-provisioner status --all     # every passthrough-capable device
kata-device-provisioner status --probe   # read live CC mode and the RDMA path (root, maps BAR0)

kata-device-provisioner apply --mode on  # provision this node
kata-device-provisioner apply --mode off --p2p-rdma  # and the GPUDirect RDMA path
kata-device-provisioner uninstall        # remove the boot config
```

`uninstall` removes the boot configuration and the NFD fact; live bindings and
CC mode stay unchanged, so it only stops the node from restoring the bindings
after its next reboot.

Every kernel path is a flag (`--sysfs`, `--proc`, `--dev-vfio`,
`--host-root`), so the whole thing can be exercised against a directory tree
instead of a node.

The node needs an IOMMU enabled on the kernel command line and `kmod`
installed; `vfio-pci` is loaded for you on the first run, using the host's own
`modprobe`. Which module a device takes is the kernel's call, read from its
alias table. Where the table is silent, the CC GPUs the catalog knows as
noncoherent, the NVSwitches and the management ConnectX PFs take plain
`vfio-pci`, which is right for them; a coherently attached GPU with no
`nvgrace_gpu_vfio_pci` to claim it is refused instead, and so is a GPU the
catalog does not know, since neither can prove generic `vfio-pci` safe. A
target another driver holds, a management PF still on `mlx5_core` say, is
refused before any GPU mode changes, naming the holder.

`--p2p-rdma` refuses a node with a ConnectX on the path that does not expose
the ATS capability. The error names the `mlxconfig` command. The setting is
active after a reboot.

Every target must sit in an IOMMU group, and in one VFIO can hand to a VM. A
group holding devices that go to different VMs, two GPUs or a GPU beside a
fabric function, is refused, since VFIO gives a group to one VM at a time; so
is a group where a function outside the run stays on a host driver, since VFIO
would refuse the group. The fabric's functions may share a group, under PPCIE
the whole board may, and the bridges every GPU sits behind never count, since
the port driver leaves DMA ownership alone. All of it is checked before a GPU
mode changes. Whether a GPU shares its group with the data-path ConnectX PFs
behind the same PCIe switch depends on the kernel; where it does, those PFs
must leave `mlx5_core` before the GPUs can be provisioned.

## Deploying it

Cluster-wide fan-out is one privileged, token-free Job per node via
[`k8s-job-dispatcher`](https://github.com/kata-containers/k8s-job-dispatcher):

```sh
helm install kata-device-provisioner deploy/helm/kata-device-provisioner \
  --namespace kata-system --create-namespace \
  --set ccMode=on \
  --set 'job.nodes={gpu-node-1}'
```

Released charts are published to
`oci://ghcr.io/kata-containers/kata-device-provisioner-charts/kata-device-provisioner`,
so the same install works without a checkout by using that reference and
passing `--version`. See [RELEASING.md](RELEASING.md).

`job.nodes` names nodes outright, which is the quick way to try one machine.
Drop it and set `nodeSelector` to provision a fleet — an empty one selects every
node in the cluster, so select deliberately.
[`profiles/`](deploy/helm/kata-device-provisioner/profiles/README.md) has ready
-made values for HGX Hx00 and HGX Bx00 boards and for discrete PCIe cards, and
shows how to read a node before choosing between them.

A node can ask for a different mode with the label the GPU Operator already
uses, for the modes the release enables:

```sh
helm upgrade ... --set 'ccModeOverrides={ppcie}'
kubectl label node gpu-node-2 nvidia.com/cc.mode=ppcie
```

Each enabled mode gets a dispatcher run of its own, and `ccMode` covers the
rest. The label is read when a rollout starts, so editing it takes effect on the
next `helm upgrade` — nothing watches it.

`helm uninstall` removes the boot configuration and the NFD fact and releases
the devices; it leaves CC mode alone, because reverting it costs a GPU reset
per device.

The per-node Jobs are privileged and share the host's PID namespace, so on a
cluster that enforces Pod Security the namespace needs to allow it:

```sh
kubectl label namespace kata-system pod-security.kubernetes.io/enforce=privileged
```

See [`values.yaml`](deploy/helm/kata-device-provisioner/values.yaml) for the
rest.

## Status

Early, but the pipeline runs end to end. Every stage is implemented and tested
against a mocked sysfs, and the command-line path has been validated on real
hardware. All four modes including PPCIE are implemented, NVSwitches and all.

On an HGX H100 board: discovery, `cc=on` across all eight GPUs, and `ppcie` over
the GPUs and all four NVSwitches, each verified by re-reading the hardware, with
the mode and the binding surviving a cold reboot.

On a GH200: multi-domain PCI, refusal to raise a mode the Grace CPU cannot back, BAR0
on a coherent GPU, and `nvgrace_gpu_vfio_pci` resolved from the alias table and
re-bound across a cold boot by the generated udev rule — see
[ARCHITECTURE.md](ARCHITECTURE.md#variant-drivers-need-a-udev-rule-instead).

## See also

- [ARCHITECTURE.md](ARCHITECTURE.md) — boundary, pipeline, decisions
- [RELEASING.md](RELEASING.md) — versioning, prereleases, cutting a release
- [CLAUDE.md](CLAUDE.md) / [AGENTS.md](AGENTS.md) — contributor and agent guidance
