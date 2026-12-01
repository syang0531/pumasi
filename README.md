# Pumasi

[![Release](https://img.shields.io/github/v/release/syang0531/pumasi)](https://github.com/syang0531/pumasi/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

**Turn the computers you already have into one cluster.** Pumasi pools the
machines you own (the gaming PC, the work laptop, the 2014 iMac in the
corner) into one private cluster and runs batch jobs across them. It is
one small Rust binary, the same on Linux, macOS and Windows, x86_64 and
ARM64. There is no cloud account to open and no port to forward: the
machines reach each other through NAT.

> [한국어 README](README.ko.md)

![A job spreading over four machines in the Pumasi dashboard](docs/images/dashboard-demo.gif)

*The built-in dashboard while a 24-task job runs on a demo cluster (four
agents on one Linux machine).*

A task runs in one of three ways, behind the same job file:

- **WebAssembly** modules in a sandbox, on every machine.
- **Docker** images (Python, any packages, GPUs, optional network) on the
  machines you allow.
- **MicroVMs**: the same images, each task in its own VM with its own
  kernel, which is safe enough for machines other people lend you.

What is in it:

- [Windows](#windows) as a full host for all three, and
  [Macs, old Intel ones too](#macs-old-intel-ones-too): a 2013-2014 Mac
  runs WebAssembly jobs, and microVM jobs from macOS 11.
- [GPUs](#gpu-jobs): NVIDIA with CUDA in Docker, and
  [any GPU through WebGPU](#webgpu-any-gpu-from-a-wasm-job-experimental)
  (experimental).
- Machines that are not servers: they take work
  [only when idle, on AC power or at night](#when-a-machine-takes-work),
  and the cluster handles [machines that sleep](#machines-that-sleep)
  (Wake-on-LAN included).
- A [web dashboard](#web-dashboard), [monitoring and alerts](#monitoring-and-alerts),
  a [file store](#the-cluster-file-store) and
  [k8s-style management](#cluster-management) (labels, quotas, priorities,
  drain).
- An [HTTP API](#using-the-cluster-from-anywhere-http-api) to use the
  cluster from anywhere: CI, a cloud sandbox, your own programs.
- [Other people's machines](#other-peoples-machines-invites-compute-units-and-checks)
  by invite, with signed usage receipts and spot checks of their results.
- [OS services](#run-the-agent-the-control-plane-and-the-dashboard-as-services),
  [signed cluster-wide upgrades](#upgrading-every-agent-at-once),
  [control plane replicas](#control-plane-replicas-and-backups), and
  [SSO and an audit log](#running-it-for-an-organization-sso-audit-log-operations).

*Pumasi* (품앗이) is the Korean custom of neighbours taking turns working
each other's fields.

**Status.** Pumasi is at 1.7 and it is young: so far it has been used on
one home cluster, of Windows PCs (one with an RTX 3080) and a 2014 iMac,
since November 2026. It has had an internal security review but no
outside audit yet ([SECURITY.md](SECURITY.md)), and the
[roadmap](#roadmap) lists what is not done. Bug reports and
questions are welcome in the [issues](https://github.com/syang0531/pumasi/issues).

## Install

Every release has a `pumasi` binary for Linux (x86_64, aarch64; glibc 2.28
or later, so any distribution from 2018 on; on Alpine build from source with
`--target x86_64-unknown-linux-musl`, which has no GPUs),
macOS (x86_64 from 10.15, Apple Silicon) and Windows (x86_64, ARM64), a
`SHA256SUMS` file, and two install scripts that download the right binary
and check its checksum:

```sh
# Linux, macOS: installs to /usr/local/bin as root, else ~/.local/bin
curl -fsSL https://github.com/syang0531/pumasi/releases/latest/download/install.sh | sh
```

```powershell
# Windows: installs to Program Files\Pumasi (administrator) or %LOCALAPPDATA%, adds it to PATH
irm https://github.com/syang0531/pumasi/releases/latest/download/install.ps1 | iex
```

Options: `--version v1.7.0` / `-Version`, `--dir` / `-Dir`, and a join
ticket to also install the agent as a service
([services](#run-the-agent-the-control-plane-and-the-dashboard-as-services)):
`curl ... | sudo sh -s -- --ticket pumasijoin... -- --allow-microvm`, or
`& ([scriptblock]::Create((irm .../install.ps1))) -Ticket pumasijoin...`.
Or build from source: `cargo build --release -p pumasi-cli`.

## Try it in five minutes

One machine is enough to try it; add the others when it works.

```sh
# 1. On one machine: start the control plane. It prints a join command.
pumasi cluster start --name homelab

# 2. On every machine that should take work (the first one too, in
#    another terminal): paste the join command.
pumasi agent join pumasijoin...

# 3. Anywhere the admin ticket is (the first machine by default):
pumasi status
```

```
cluster homelab (851765067d)

NODE         NAME             STATE     ROLE     PLATFORM       VERSION   EXECUTORS    SLOTS  RUNNING  ...
e993d728f5   attic-server     online    owner    linux/x86_64   1.6.0     wasm             2        0
67d944c4ec   desk-pc          online    owner    linux/x86_64   1.6.0     wasm             2        0
4cf0f33834   mini             online    owner    linux/x86_64   1.6.0     wasm             2        0
8d2920d244   old-laptop       online    owner    linux/x86_64   1.6.0     wasm             2        0

ready for account owner now: wasm 4, docker 0, microvm 0, GPU 0
```

Run the sample job, 16 shards of a Monte Carlo estimate of pi. Its
WebAssembly module is in the repository already built, so nothing else
needs installing:

```sh
git clone --depth 1 https://github.com/syang0531/pumasi && cd pumasi
pumasi run examples/montecarlo/job.toml --output
```

```
submitted job 5baf22a6d3ea911c (16 tasks)
running: 0/16 done, 8 running, 0 failed
running: 8/16 done, 8 running, 0 failed
succeeded: 16/16 done, 0 running, 0 failed
job 5baf22a6d3ea911c "estimate-pi": succeeded
  executor wasm
  submitted by cluster admin
  account owner  cost 0 CU  deterministic
  tasks 16  succeeded 16  failed 0  fuel 6000109645
  [0] ok node=mini attempts=1 44ms
0 3926363 5000000
  [1] ok node=old-laptop attempts=1 42ms
...
```

Reduce the shard outputs locally with the same module:

```sh
pumasi run examples/montecarlo/job.toml -o | grep -E '^[0-9]+ ' \
  | pumasi exec examples/montecarlo/montecarlo.wasm reduce
# pi ~= 3.141691 from 80000000 samples in 16 shards
```

Then open the dashboard. It is part of the binary and runs on your own
machine:

```sh
pumasi ui
```

![The dashboard's overview page](docs/images/dashboard-overview.png)

From here: run [Python in Docker](#docker-jobs-python-files-and-more),
keep the cluster running across reboots with
[services](#run-the-agent-the-control-plane-and-the-dashboard-as-services),
or add machines on [other networks](#machines-on-other-networks-and-your-own-relay).
To change the sample, edit `examples/montecarlo/src/main.rs` and build it
again (the two commands are in its `job.toml`).

## Guide

### Docker jobs: Python, files and more

Start the agents that may run containers with `--allow-docker` (Docker or a
compatible CLI must be installed there; on Windows, `pumasi docker setup`
or Docker Desktop with the WSL 2 backend in Linux containers mode):

```sh
pumasi agent join pumasijoin... --allow-docker
```

Then run the Python word count sample. It ships a script and a folder of
text files to 4 containers and brings back each one's `/output`:

```sh
pumasi run examples/python-wordcount/job.toml --output
python3 examples/python-wordcount/merge.py pumasi-out/<job id>
```

```
submitted job 6d916b0dc63f63ea (4 tasks)
succeeded: 4/4 done, 0 running, 0 failed
job 6d916b0dc63f63ea "wordcount": succeeded
  executor docker (python:3.12-slim)
  tasks 4  succeeded 4  failed 0  output files 4
  [0] ok node=a8bce3f98f attempts=1 734ms
shard 0/4: 3 files, 2164 words
...
saved 4 output files to pumasi-out/6d916b0dc63f63ea
```

A job that should run wherever an image can run sets `executor =
"image"` (1.5): each task runs in Docker on a node that has Docker and in
a microVM on a node that has only microVMs (an old Mac, say), with the
same files and output. `pumasi job ID` shows which one each task used
(`as=docker` or `as=microvm`), and each is billed at its own rate:

```toml
image = "python:3.12-slim"
executor = "image"
```

### MicroVM jobs: containers on machines you do not own

A container shares the host's kernel, so Docker jobs are for your own
machines. The microVM executor runs the same OCI images, but boots every
task in its own lightweight VM ([Firecracker](https://firecracker-microvm.github.io/)
on Linux with KVM, Apple's Virtualization.framework on macOS 11+, QEMU with
WHPX on Windows, or QEMU elsewhere) with its
own Linux kernel and no network unless the job asks for one. The job file
only adds `executor = "microvm"`:

```sh
# Once per machine (Linux with KVM, macOS 11+, Windows 10/11 x86_64; on
# Windows run it from an administrator terminal, since it installs QEMU).
pumasi vm setup
pumasi vm run python:3.12-slim -- python -c 'import platform; print(platform.release())'
# 6.1.102   <- the guest kernel, not the host's

pumasi agent join pumasijoin... --allow-microvm
pumasi run examples/python-wordcount/job-microvm.toml --output
```

`pumasi vm setup` downloads a pinned guest kernel (plus Firecracker on Linux,
QEMU on Windows) and checks their SHA-256; `pumasi vm status` shows what is
installed and which VM monitor will be used. Release binaries carry the
guest init (the VM's PID 1); a source build needs `--guest`, a static
Linux build of `pumasi-guest`
(`cargo build --release -p pumasi-guest --target x86_64-unknown-linux-musl`).
The agent pulls images itself (no Docker needed), formats the VM disks
itself (no e2fsprogs), and unpacks images inside a VM, so untrusted image
layers never touch the host's filesystem.

With `network = true` a microVM gets a network card that reaches **public
addresses only**. Its other end is a gateway inside the agent, not a host
network device: the agent opens each connection itself after checking the
destination, and never connects to private ranges (10/8, 172.16/12,
192.168/16, 100.64/10), loopback, link-local (cloud metadata), multicast,
reserved ranges, any address of the host itself, or port 25. DNS goes to the
host's resolver; TCP and UDP (so QUIC) are forwarded, and IPv6 too where
the host has it, and pings (ICMP echo, 1.24) under the same rules. Network jobs need QEMU or macOS 11+
(Virtualization.framework, including the 2013-2014 Intel Macs on Big Sur)
on the node, or Firecracker with an agent running as root on Linux (1.18,
through TAP devices; Firecracker nodes use QEMU when it is installed;
`pumasi vm status` says whether they can), and only go to nodes that can.

**Allow lists and caps (1.18).** `network = ["pypi.org:443",
"*.pythonhosted.org:443", "203.0.113.0/24"]` narrows a microVM job's
network to what it names: names (with `*.` for subdomains), addresses and
ranges, each with an optional port or port range. DNS answers only the
listed names, and connections go only to listed addresses or to what DNS
gave for a listed name; private ranges, the host and port 25 stay blocked
even when listed. `network = { allow = [...], mbps = 20 }` also caps each
direction (`network = { mbps = 20 }` caps without a list). Since 1.27
Docker jobs take them too, on nodes with the Docker engine (Linux, or
the WSL distro of `pumasi docker setup` on Windows; label
`docker.net=true`): the container joins the network of a small helper
container wired to the same gateway, so the same rules and the same
receipts apply. Docker Desktop, Podman and rootless Docker refuse them.
Schedules take them too (1.21). What a task's guest sent and received
is on its receipt (`pumasi receipts` lists it), signed by the node and billed
both ways at the price list's egress rate.

**Warm microVMs (1.14).** Each image is unpacked onto a disk once per node
and kept by digest, and the agent keeps a guest of each image it just ran
booted and waiting: the next task of that image (with the same CPUs and
memory) goes straight to it, skipping the VMM start, the kernel boot and
the mounts. On an old Intel Mac that is most of a short task; a guest still
runs one task and powers off, so nothing is shared between tasks. Two warm
guests at most by default (`--warm-vms N`, `0` turns it off), none on
battery power, each let go after ten idle minutes. Tasks with GPUs boot
their own VM.

Since 1.24 network tasks start warm too: a waiting guest has a network
card whose gateway is closed until a task takes the guest, and then
that task's allow list and caps apply. A waiting guest also gives its
memory back to the machine (a balloon: QEMU, Firecracker and
Virtualization.framework), and the pool keeps 1 GiB or a tenth of the
memory free, whichever is more, using at most half, so an 8 GB iMac
loses little to it. With Firecracker the first task of a size (CPUs,
memory, a network or not) restores a saved guest instead of booting one
(QEMU does the same only without KVM, where it gains), made the first
time it is needed and kept per kernel; `PUMASI_VM_SNAPSHOTS=0` turns
that off.

### GPU jobs

Ask for GPUs in the job file and the scheduler places each task on a node
with that many free GPUs, hands the task exactly those devices, and bills
their time on the receipt:

```toml
image = "pytorch/pytorch:2.5.1-cuda12.4-cudnn9-runtime"
command = ["python", "/input/train.py", "{shard}", "{shards}"]
files = ["train.py"]
shards = 4
gpus = 1                              # per task; "all" for every GPU of the node
gpu = { vendor = "nvidia", min_vram_gb = 8 }   # optional; implies gpus = 1
```

```sh
pumasi gpu list                       # this machine's GPUs, benchmarked
pumasi gpu check                      # what jobs could do with them, and how to fix what is missing
pumasi run examples/pytorch-cuda/job.toml --output
```

- **NVIDIA**: found through NVML (the driver's own library, loaded when
  present) and benchmarked with the CUDA driver (FP32 throughput, memory
  bandwidth, and a hash rate for the cluster's GPU check). Docker jobs get
  them with `--gpus device=...`, which needs the NVIDIA Container Toolkit on
  Linux; Docker Desktop on Windows has it built in (WSL 2).
- **AMD** (Linux): found in sysfs and benchmarked over WebGPU (Vulkan)
  since 1.10: FP32, memory bandwidth and the hash rate for the GPU check;
  without a Vulkan driver FP32 is estimated from the compute units and
  clock. Docker jobs get `/dev/kfd` and the GPU's render node (ROCm
  images, see `examples/pytorch-cuda/job-rocm.toml`).
- **Intel and Apple GPUs**, and any GPU without CUDA, are used by wasm jobs
  through WebGPU (below).
- **MicroVMs (experimental)**: a GPU bound to `vfio-pci` on Linux, with a
  clean IOMMU group and no display attached, can be passed through to a
  microVM, which boots a GPU guest kernel and loads its own NVIDIA driver
  (`scripts/kernel/build-gpu.sh` builds the bundle, `pumasi vm setup
  --gpu-bundle DIR` installs it, `pumasi gpu check` prints the binding
  commands). This lets providers lend GPUs without sharing their kernel.

GPU time costs `gpu-tflops-hour` (default 0.1 CU per FP32 TFLOPS per hour)
plus `gpu-vram-gib-hour` (0.3 CU per GiB of GPU memory per hour) on top of
CPU and memory, so a 12 GiB, 12.7 TFLOPS card costs about 4.9 CU an hour.
Your own machines are billed at what they measured. A provider's GPU is
timed by the control plane first, with a challenge only that GPU can answer
quickly (with CUDA, or over WebGPU for GPUs without it); a wrong answer is
a strike and bills nothing, a GPU slower than it claims is billed at what
was timed, and one that cannot take the challenge is billed at 10 TFLOPS
at most. Checks are repeated at the result check rate. GPU results
themselves are not deterministic, so they are not re-run. `pumasi node
<id>` shows each GPU and what it is billed at; `--no-gpus` keeps an
agent's GPUs out of the cluster.

**Parts of a GPU (1.10).** `gpus = 0.5` (any hundredth up to 0.99) gives
a Docker task part of one GPU: tasks share it, time-sliced by the driver,
while their parts add up to at most one, and each pays for its part (the
receipt says `RTX 3080 (0.5 GPU)`). The task gets `PUMASI_GPU_FRACTION`
and the settings that keep TensorFlow and JAX to their part of the memory.
Since 1.16 a part of an NVIDIA GPU (Volta or newer) on a Linux agent
running as root runs under NVIDIA's MPS server, which the agent starts
(`nvidia-cuda-mps-control`, from the driver packages): the part gets its
share of the GPU's memory as a hard limit (an allocation past it fails
with an out-of-memory error, and the other parts keep running) and its
share of the GPU's threads. Elsewhere (Windows and WSL have no MPS, an
agent as another user, `--no-gpu-mps`, an image that runs as another user)
parts are time-sliced and share memory on trust, so PyTorch code should
call `torch.cuda.set_per_process_memory_fraction` as
`examples/pytorch-cuda/train.py` does; `pumasi node` says which a GPU
does. MPS stops accidents, not a hostile task, which could unset the
limit inside its own container; MIG slices are the hard boundary. A whole-GPU task waits for a GPU no
part is on, and `pumasi label NODE gpu.share=off` keeps a node's GPUs
whole. An NVIDIA GPU in MIG mode is listed as its slices, each a GPU of
its own with its own memory, benchmarked and checked like a whole GPU
since 1.16.

**What each run did on its GPUs, and GPU health (1.25).** Each run's GPU
time and the most GPU memory it held show in `pumasi job` and on the
job's page: from NVML for NVIDIA GPUs and DRM fdinfo for AMD and Intel on
Linux, and from the per-process GPU counters on Windows, for the run's
own processes; a run that held a GPU alone where no per-process figure
exists (Docker Desktop, macOS) gets the whole GPU's, marked "(whole
GPU)". A run on part of a GPU that used more memory than its part, or
kept the GPU busier, is pointed out. The agent also watches NVIDIA GPUs
for Xid errors, ECC errors, throttling and PCIe replays, which the
cluster logs as events; a GPU with three hardware errors in a day is
**cordoned**: no new runs go to it, the `gpu` alert fires, and `pumasi
gpu uncordon NODE GPU` (or the node's page) clears it once it is fixed.

```sh
pumasi gpu health                     # cordoned GPUs and the latest GPU events
pumasi gpu cordon pc-3080 0           # by hand; `pumasi gpu uncordon pc-3080 0` clears it
```

### WebGPU: any GPU from a wasm job (experimental)

A wasm job that asks for `gpus = 1` gets one GPU through WebGPU: the agent
opens it with [wgpu](https://wgpu.rs) on whatever the machine has (Vulkan
on Linux, Metal on macOS, DX12 on Windows, OpenGL as a fallback), and the
module runs WGSL compute shaders on it, and since 1.16 draws with
textures, samplers and render passes, through a small host API, the
`pumasi_webgpu` imports. `gpus = 2` (up to 8, 1.16) gives a task several
adapters of one node. It is the only way to use GPUs without CUDA:
Intel and AMD integrated GPUs, the GPUs of old Intel Macs, Apple Silicon.
The sandbox stays the same: no network, no files outside `/input` and
`/output`, and the job's memory limit and timeout cover the GPU too.

```sh
pumasi gpu webgpu                     # the adapters this machine offers, benchmarked
cargo build --release --target wasm32-wasip1 --manifest-path examples/webgpu/Cargo.toml
pumasi exec --gpu --webgpu-software examples/webgpu/target/wasm32-wasip1/release/matmul.wasm 256
# adapter: llvmpipe (LLVM 20.1.2, 256 bits) (vulkan)     <- a software rasterizer; real GPUs are far faster
# matmul 256x256: gpu 26.2 ms (1.3 GFLOPS; 172.7 ms with uploads and compile), cpu 47.9 ms (0.70 GFLOPS), speedup 1.8x
# checksum gpu 4.178840e6 cpu 4.178840e6; max relative error 0.00e0 (tolerance 1e-3): ok
pumasi agent start --allow-webgpu     # offer this machine's adapters to the cluster
pumasi run examples/webgpu/matmul.toml --output
```

```toml
module = "matmul.wasm"
gpus = 1                              # one WebGPU adapter per task (up to 8, 1.16)
gpu = { vendor = "intel" }            # optional: nvidia, amd, intel, apple, any
```

The examples in `examples/webgpu` (a tiled matrix multiplication, a
Gaussian blur of a PPM image and, since 1.16, `render`, which draws
blended triangles over a sampled texture) check the GPU's answer against
the same computation on the CPU and print both speeds; `src/lib.rs` there
is a small Rust wrapper of the host API to copy. The calls are:

| Import (`pumasi_webgpu`) | Does |
| --- | --- |
| `adapter(ptr, cap) -> len` | the task's GPU as JSON (name, backend, limits); -1 without one |
| `shader(src, len, entry, entry_len) -> handle` | compiles a WGSL compute entry point (automatic layout) |
| `buffer(size: i64) -> handle` | a zero-filled storage buffer (size a multiple of 4) |
| `write(buf, offset: i64, src, len)` / `read(buf, offset: i64, dst, len)` | copy memory to and from a buffer; `read` waits for earlier dispatches |
| `dispatch(shader, bufs, n, x, y, z)` | runs x*y*z workgroups with `n` buffers bound at `@group(0) @binding(0..n)` |
| `wait()` / `release(handle)` | wait for every dispatch; free a shader or buffer |
| `error(ptr, cap) -> len` | why the last call failed (WGSL compile errors included) |
| `adapters() -> n` / `select(index)` | 1.16: how many GPUs the task has; which one new objects go to (objects stay on theirs) |
| `texture(json, len)` / `sampler(json, len) -> handle` | 1.16: from a `GPUTextureDescriptor` / `GPUSamplerDescriptor` as JSON |
| `render_shader(src, len, json, len) -> handle` | 1.16: a render pipeline from WGSL and a `GPURenderPipelineDescriptor` as JSON |
| `write_texture` / `read_texture(tex, mip, x, y, z, w, h, d, ptr, len)` | 1.16: copy tightly packed texels to and from a texture region |
| `bind_group(shader, group, entries, n) -> handle` | 1.16: `n` (binding, handle) pairs of buffers, textures and samplers for one group |
| `dispatch_groups(shader, groups, n, x, y, z)` | 1.16: a compute dispatch with bind groups at `@group(0..n)` |
| `render(json, len)` | 1.16: one render pass (attachments, bind groups, vertex and index buffers, draws) |
| `dispatch_timed(shader, bufs, n, x, y, z) -> i64` | 1.25: `dispatch`, then waits and answers the pass's GPU time in nanoseconds (adapters with `timestamp-query`; -1 without) |

Descriptors use WebGPU's own names (`{"size":[256,256],"format":"rgba8unorm"}`,
`"topology":"triangle-list"`), with handles where WebGPU takes objects.
Every call returns a negative number when it fails. They map one to one
onto WebGPU, so modules can move to the component model's `wasi:webgpu`
(wasi-gfx) once Wasmtime runs it. Agents offer WebGPU only with
`--allow-webgpu` (providers too: WebGPU validates every shader and bounds
checks every access, as browsers do, but it still reaches the GPU driver).
An adapter that is one of the node's listed GPUs shares its slot, so a
Docker job and a WebGPU job never use the same GPU at once. Its time is
billed like any GPU's, at the FP32 rate the agent measured with a WGSL
shader; since 1.10 the cluster times a provider's adapter with the GPU
challenge over WebGPU (until then it is billed at 1 TFLOPS at most). The
job's timeout covers shaders too: the GPU work runs in a worker process
that the agent ends at the timeout, so a shader that never ends stops
there (`examples/webgpu/forever.toml`). Devices are opened with
`shader-f16` and subgroups where the adapter has them, and since 1.25
`timestamp-query` (with `dispatch_timed`, the GPU time of one dispatch in
nanoseconds), `float32-filterable` and BC, ETC2 and ASTC compressed
textures; `gpu = { features = ["shader-f16"] }` sends a job only to such
adapters.
GPU results differ slightly from GPU to GPU, so these jobs are not
deterministic and are never re-run to check them. CI runs the examples on
Linux (lavapipe, a software Vulkan driver), Windows and macOS and compares
the results across them; real GPUs are checked by hand.

### Windows

Everything works on Windows 10 and 11, x86_64 and Arm: WASM jobs out of
the box, Docker jobs through a WSL distro Pumasi manages (or Docker
Desktop), microVM jobs through QEMU with the Windows Hypervisor Platform
(WHPX). From an administrator PowerShell:

```powershell
# Once: the hypervisor API QEMU uses, then reboot.
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform

pumasi vm setup        # guest kernel + pinned QEMU (installed into ~\.pumasi\vm\qemu)
pumasi vm status       # "whpx usable" means hardware-accelerated microVMs
pumasi docker setup    # Docker in WSL, from boot, no Docker Desktop (1.11)
pumasi service install --ticket pumasijoin... -- --allow-microvm --allow-docker
```

**Docker without Docker Desktop (1.11).** `pumasi docker setup` installs
Docker (Ubuntu's `docker.io`) in a small WSL 2 distro, `pumasi-docker`,
that a hidden local account (`pumasi-wsl`) owns, and registers a scheduled
task that starts it at boot, before anyone signs in, and keeps `dockerd`
running. With an NVIDIA driver on Windows it adds the NVIDIA Container
Toolkit, so GPU Docker jobs work there too (WSL's CUDA support). The
daemon listens only on `127.0.0.1:2376` with mutual TLS (the client
certificate is readable by SYSTEM and administrators only), the distro has
no Windows drives and cannot start Windows programs, and every file lives
in `C:\ProgramData\Pumasi\wsl-docker`. An agent with `--allow-docker` uses
it whenever it is set up; to keep using Docker Desktop on such a machine,
give the agent `--docker-bin "C:\Program Files\Docker\Docker\resources\bin\docker.exe"`.
`pumasi docker status` shows the task, whether Docker answers and the end
of its log; `pumasi docker remove` takes it all away again, in one go
since 1.17: it unregisters the distro and shuts the account's WSL VM down
first, and when Windows still holds the account's profile, a boot task
removes it at the next restart, so there is nothing to run again. Running `setup` again repairs a machine where someone changed
the account (disabled, locked out, made an administrator) or the task
(disabled, another program, a time limit) by hand (1.17). Without WSL,
`setup` installs it (`wsl --install --no-distribution`); after the restart
the task sets Docker up on its own.

**Windows on Arm (1.11).** `pumasi vm setup` installs QEMU's native Arm
build, and microVMs run with WHPX on Windows 11 24H2 and later (QEMU 11),
in software emulation before that; the agent boots one probe VM to tell
and says which.

- Without WHPX (feature off, or virtualization disabled in the firmware)
  microVMs still run, in QEMU's software emulation: correct but several
  times slower. `PUMASI_QEMU_ACCEL=tcg` forces that, e.g. to compare.
  The agent also boots one small probe VM at start and falls back to that
  emulation when WHPX is there but breaks the VM's disks, as it does nested
  in cloud VMs; the log says so.
- With Docker Desktop instead, it must run with the WSL 2 backend and
  Linux containers. Docker Desktop starts with the signed-in user, so such
  a machine nobody is logged into takes only WASM and microVM jobs; `pumasi
  docker setup` has no such limit.
- `pumasi service install` adds a firewall rule letting the agent receive
  UDP on private and domain networks, so peers connect directly instead of
  through the relay; `service uninstall` removes it. On a network Windows
  calls Public, connections go through the relay unless you widen the rule:
  `netsh advfirewall firewall set rule name="Pumasi agent (UDP in)" new profile=any`.
- The VMs and Docker CLIs an agent starts are kept in Windows Job Objects,
  so they end with the agent even if it crashes.
- `install.ps1` up to 1.2.1 left `pumasi.exe` usable only by SYSTEM,
  Administrators and the account that installed it, so another account
  got "Access is denied" running it (the service was fine). Run a newer
  `install.ps1` again, or in an administrator PowerShell:
  `icacls "C:\Program Files\Pumasi\pumasi.exe" /reset`.

#### Windows Smart App Control

Pumasi's Windows binaries are not code-signed yet. Smart App Control in
Windows 11 blocks unsigned programs that Microsoft's cloud service does not
already know, so on a machine where it is on (not in evaluation mode):

- running a newly downloaded `pumasi.exe` shows "Smart App Control blocked
  an app that may be unsafe", and a service whose binary is blocked does not
  start;
- an agent offered a new binary by `pumasi upgrade rollout` tries it
  (`--version`) before swapping it in, so it keeps running the old one, and
  `pumasi upgrade status` says "Windows blocked the new binary: Smart App
  Control or an App Control policy does not allow it". That node stays on
  its version; nothing else breaks.

To check, open Windows Security > App & browser control > Smart App Control
settings, or look for event 3077 naming `pumasi.exe` in Event Viewer under
Applications and Services Logs > Microsoft > Windows > CodeIntegrity >
Operational. Until releases are signed, turn Smart App Control off on that
machine and run `install.ps1` there again from an administrator PowerShell:
it restarts the Pumasi services on the new binary. (A rollout does not offer
a node a binary that already failed there.) `install.ps1` itself runs the
download once before it replaces anything, so a blocked binary never
replaces a working one. Windows 11 25H2 can turn Smart App Control back on
later; older versions need a reset of Windows for that. Machines managed with App Control for Business or AppLocker need their
administrator to allow `pumasi.exe` instead.

### Macs, old Intel ones too

Any Mac from macOS 10.15 runs the agent, including the 2013-2014 Intel
models whose last macOS is 10.15, 11 or 12:

| Mac | Last macOS | WASM | microVM | Docker |
| --- | --- | --- | --- | --- |
| Mac mini (Late 2014), Mac Pro (Late 2013) | 12 Monterey | yes | yes | no |
| MacBook Air (Mid 2013, Early 2014), MacBook Pro (Late 2013, Mid 2014), iMac (Mid 2014, 5K Late 2014) | 11 Big Sur | yes | yes | no |
| iMac (Late 2013), MacBook Pro (Early 2013) | 10.15 Catalina | yes | no | no |
| Apple Silicon | current | yes | yes | with Docker Desktop |

From macOS 11, microVMs run on Apple's Virtualization.framework, built
into macOS: nothing to install, and `pumasi vm setup` only downloads the
guest kernel and signs a helper copy of the binary (the framework only
serves signed programs). Docker Desktop and Homebrew's QEMU support only
recent macOS releases, so old Macs take WASM and microVM jobs. A Mac
whose macOS is too old for what you need (Catalina has no microVMs, none
of them has Docker) can run Linux instead:
[docs/linux-on-old-macs.md](docs/linux-on-old-macs.md) is a step-by-step
guide for the 2013-2014 models.

```sh
curl -fsSL https://github.com/syang0531/pumasi/releases/latest/download/install.sh | sudo sh
pumasi vm setup        # macOS 11+: guest kernel + signed VM helper
pumasi vm status       # "vz usable" means microVMs work
sudo pumasi service install --ticket pumasijoin... -- --allow-microvm --only-on-ac --idle-minutes 10
```

### When a machine takes work

Machines people use can lend themselves only when nobody notices. Agent
options (also after `--` in `pumasi service install`):

| Option | Effect |
| --- | --- |
| `--only-on-ac` | No new tasks while on battery |
| `--idle-minutes 10` | No new tasks until keyboard and mouse have been idle 10 minutes |
| `--hours 22:00-07:00` | No new tasks outside these local times (several: `00:00-08:00,12:00-13:00`) |
| `--max-cpu-percent 50` | Offer half the CPUs: image jobs that need more go elsewhere, slots follow |
| `--slots N` | Tasks at once (default: one per CPU offered, but at most one per GiB of memory beyond the first two) |
| `--on-pause requeue` | When the machine pauses, its running tasks move to other nodes at once (default `finish`: they run to the end) |
| `--allow-sleep` | Do not keep the machine awake while tasks run |
| `--wake-on-lan` | Let the cluster wake this machine over its LAN when work is waiting |

A paused machine gets no new tasks and finishes the ones it is running
(or hands them back with `--on-pause requeue`, which costs the task no
attempt); `pumasi status` shows it as `paused` with the reason (e.g. "on
battery power"). Idle time comes from the whole machine on macOS (so a
LaunchDaemon sees it) and from terminals and desktop sessions on Linux.
On Windows, a service cannot see the keyboard and mouse, so the agent
service starts a small helper (`pumasi idle-helper`, no window) in the
signed-in user's session and reads the idle time from it; with nobody
signed in the machine counts as idle. Nothing to set up.

### Machines that sleep

Desktops and laptops go to sleep. From 1.5 the agent deals with it:

- **It keeps the machine awake while a task runs**, and for 30 seconds
  after the last one (macOS power assertion, Windows power request,
  `systemd-inhibit` on Linux). Only the idle timer is held back: the
  lid, the power button and the Sleep menu still work, and the display
  still turns off. `--allow-sleep` turns this off.
- **It says goodbye before the machine sleeps.** The control plane moves
  its tasks to other nodes at once, without waiting for the node timeout
  and without costing them an attempt, and shows the node as `asleep`
  instead of `offline`; the `node_offline` alert does not fire for it.
  When the machine wakes, the agent reconnects by itself.
- **The cluster wakes it when work is waiting** (Wake-on-LAN), if its
  agent runs with `--wake-on-lan`. A sleeping node is woken at once for
  work that no online node can run, and after `--wake-after` (control
  plane option, default `10m`, `never` to turn it off) for work that is
  waiting for busy nodes. By hand: `pumasi node wake NODE`, or the
  **Wake** button on the dashboard's node page.

```sh
pumasi service set -- --wake-on-lan            # on the machine that may be woken
pumasi node laptop                             # its network cards and whether the cluster can reach them
pumasi node wake laptop
```

The magic packet does not cross routers, so it is sent by machines of the
cluster that are on the sleeping machine's LAN: the control plane itself
when it is there, and up to two online agents (1.5 or newer). A cluster
with a single machine on that LAN cannot wake it. The agent does not
change the machine's own settings; turn Wake-on-LAN on once:

| Machine | Setting |
| --- | --- |
| Mac | System Settings > Energy (laptops: Battery > Options) > **Wake for network access**, or `sudo pmset -a womp 1`. Laptops wake only on power, and reliably only over Ethernet (a Thunderbolt or USB adapter counts). |
| Windows | Device Manager > the network adapter > **Power Management**: "Allow this device to wake the computer" and "Only allow a magic packet to wake the computer"; **Advanced**: "Wake on Magic Packet" enabled. To wake from shutdown too, turn off Fast Startup (Control Panel > Power Options > Choose what the power buttons do). |
| Linux | `sudo ethtool -s eth0 wol g`; to keep it, `nmcli connection modify "Wired connection 1" 802-3-ethernet.wake-on-lan magic`. |
| BIOS / UEFI (PCs) | Enable "Wake on LAN" (also called "Power on by PCI-E" or "Resume by LAN") and disable "ErP" or "Deep sleep", which cut power to the network card. |

Wi-Fi cards rarely wake from a magic packet: `pumasi node NODE` marks
them, and a wired connection is what works.

### Other people's machines: invites, compute units and checks

A friend can lend their PC to your cluster. Invite it for their account:

```sh
pumasi invite bob                  # prints `pumasi agent join pumasijoin...` for bob to run
pumasi cu add owner 100            # 100 CU for runs on other people's machines
pumasi run examples/montecarlo/job.toml
```

- Bob's machine joins as a **provider**: it runs WASM tasks, and microVM
  tasks if bob started his agent with `--allow-microvm` (Docker only if you
  invited it with `--allow-docker` *and* bob started his agent with
  `--allow-docker`), and only for jobs whose account has CU.
- Your own machines are used first and cost nothing; work overflows to
  providers. Each provider run is priced in **compute units** (below) and
  charged to the job's account. The provider's earning is **held**
  (default 1 hour), then becomes available.
- Every run produces a **usage receipt** (fuel, wall time, memory,
  executor, a hash of the result, the CPU score and CU it was billed at)
  signed by the node and countersigned by the control plane. `pumasi
  receipts <JOB> --export r.json` exports them; `pumasi verify-receipts
  r.json` checks the signatures offline.
- WASM jobs run in **deterministic mode** by default (virtual clock, seeded
  random numbers), so every honest node computes the same result. A sample
  of provider-run tasks (10%; 50% for new providers; all of them after a
  failed check) is **re-run on another node**, preferably one of yours. A
  provider whose result disagrees loses that earning (you are refunded), gets
  a strike, and after 3 strikes gets no more tasks. If a check run's result
  wins, it replaces the provider's.
- Work that is not deterministic (Docker, microVMs, GPUs) cannot be
  checked that way, so the control plane also slips **honeypot tasks**
  with known answers into providers' queues (1.20): after a task, with a
  chance set per trust level (10% for new providers, 2% for others, 25%
  after a strike, none on machines you trust). Built-in ones are small
  seeded computations in the executor the provider just ran; `pumasi
  honeypot add <JOB>` makes copies of a finished job's tasks, which look
  exactly like your real work once one of your own machines has run them
  again with the same answer. Since 1.25 a GPU task is followed by a GPU
  honeypot: a seeded WGSL compute shader after a WebGPU task, a CUDA
  kernel in an image pinned by digest after a Docker task on an NVIDIA
  GPU; `pumasi honeypot send NODE --gpu` sends one to any node now (your
  own machines too). A wrong answer is a strike, the run's
  earning is forfeited and every earning of that account is **held** for
  a day (`pumasi honeypot release <ACCOUNT>` lets them go).
- Each provider has a **score** from 0 to 1000 (uptime, checks and
  honeypots passed or failed, runs finished or lost), shown by `pumasi
  score`, `pumasi node <NODE>` and the dashboard; placement prefers the
  higher score.

```sh
pumasi honeypot list               # policy, honeypots, latest runs, held accounts
pumasi honeypot add 7c1e04b2d9a8f310 --task 3
pumasi honeypot set --provider 50 --image python:3.12-slim
pumasi honeypot send imac --gpu    # a GPU honeypot to one node now (1.25)
pumasi score
```

```
$ pumasi job 7c1e04b2d9a8f310
job 7c1e04b2d9a8f310 "render-frames": succeeded
  executor microvm (python:3.12-slim)
  account owner  cost 0.81 CU
  tasks 8  succeeded 8  failed 0
  [0] ok node=a8020286f9 attempts=1 270114ms
  [1] ok node=46e7353324 attempts=1 268420ms cost=0.135
...
$ pumasi cu list
ACCOUNT            AVAILABLE CU           HELD          SPENT         EARNED
bob                        0.81              0              0           0.81
owner                     99.19              0           0.81              0
```

CU are bookkeeping only: the engine knows no money. `pumasi cu payout bob
10` records that 10 CU left the cluster's books (you settled with bob
outside Pumasi).

### Compute units and benchmarks

**1 CU is one reference vCPU for one hour.** The reference vCPU has CPU
score 1000 (one hardware thread of a 2.5 GHz Skylake-class server core).
Other resources have their own rates, which `pumasi prices set` changes:

| Resource | Default rate |
| --- | --- |
| CPU (Docker, microVM) | 1 CU per vCPU-hour at score 1000 |
| WASM | 1 CU per hour of reference time its fuel stands for |
| Memory | 0.25 CU per GiB-hour reserved |
| Storage (cluster file store) | 0.5 CU per GiB-month |
| Egress | 0.1 CU per GiB |

So 1 vCPU with 2 GiB for an hour is 1.5 CU, with 4 GiB 2 CU. Ledger
amounts are whole milli-CU; what a run costs below a milli-CU carries over
to the next run between the same two accounts, so many short runs add up
exactly.

Every agent **benchmarks** its machine when it starts (if its saved
profile is stale) and again every day while idle (`--bench-interval`,
`--no-benchmark`), and sends the result signed with its node key:

- **CPU**: a fixed integer kernel in the same WASM sandbox tasks run in,
  on one thread and on every offered CPU at once, as a score.
- **Memory**: copy bandwidth.
- **Disk** (under the agent's directory), fio-style with the page cache
  bypassed: sequential read and write, 4 KiB random reads one at a time
  (latency) and eight at a time (IOPS). Seek latency and speed tell a
  spinning disk (`hdd`), a SATA SSD (`ssd`) and `nvme` apart.
- **SMART** health, wear (share of rated endurance used), power-on hours
  and media errors, when `smartctl` is installed.
- **Latency**: the control plane measures the round trip on each node's
  connection itself (direct or through a relay).

CPU time is billed for **wall time x score / 1000**, so a job costs about
the same on a slow machine that takes longer as on a fast one, and WASM by
fuel, which is the same everywhere. A provider cannot simply claim a
faster CPU: until the control plane has timed it, it is billed at no more
than 1000; then the control plane sends it a fresh seed for the benchmark
kernel when it is idle, times the answer and recomputes it. The provider
is billed at no more than 1.25 times what the cluster timed, and a claim
over twice that (or a wrong answer) is a strike. Claiming shorter runs to
look fast does not pay either: the bill is time x score.

Since 1.20 the control plane times providers' **disk and memory** the same
way, and all three again every day (`pumasi honeypot set --retime 24h`):
it has the agent write seeded data with the page cache bypassed, read it
back in an order it picks and follow a chain of dependent 4 KiB reads,
and run the memory kernel with a fresh seed, timing each step itself. A
claim over twice the timing (two timings in a row) or a wrong answer is a
strike, a timing well below the last one raises the benchmark-drop alert,
and on providers the automatic `disk` label is the class the cluster
timed, never more than the profile claims, so `disk=nvme` selectors can
trust it.

```
$ pumasi bench
cpu      Intel(R) Core(TM) i5-4250U CPU @ 1.30GHz (4 threads)
         score 811 single-thread, 2035 all threads, 508 per vCPU (reference vCPU = 1000)
memory   4.0 GiB, copy 9120 MB/s
disk     ssd (the OS says ssd)
         sequential 512 MB/s read, 431 MB/s write; 4 KiB random read 96 us median, 180 us p99, 31150 IOPS (8 in flight)
smart    APPLE SSD SM0128F, health ok, 7% of endurance used, 21530 h powered on, 0 media errors
```

`pumasi status` shows each node's billed score, disk class and latency;
`pumasi node <ID>` the whole profile and what the cluster's timing found,
and `pumasi node <ID> --rebenchmark` asks it to measure again.

**Mutual mode (품앗이).** For a group pooling machines without money:
`pumasi prices set --ledger mutual --credit-limit 20`. Nobody grants CU;
lending your machine earns them, using others' machines spends them, and
an account may go down to minus the credit limit. The balances always add
up to zero.

### Machines on other networks, and your own relay

Machines join from anywhere: home, office, a cloud VM, behind NAT, with no
port forwarding. Agents and the CLI always dial out to the control plane;
connections are iroh QUIC, encrypted end to end and authenticated by key.
They try a direct path first (hole punching) and fall back to a relay,
which only forwards encrypted packets. `pumasi status` shows per node
whether its link is direct or relayed.

By default the relays are n0's public ones (the iroh developers). To use
your own, run an [iroh-relay](https://github.com/n0-computer/iroh/tree/main/iroh-relay)
server of the same major version (1.x) on a machine everyone can reach,
and start the control plane with it:

```sh
pumasi cluster start --name homelab --relay https://relay.example.com
```

Join and admin tickets then carry that relay, and agents, `pumasi login`,
`pumasi ui` and replicas use it on their own, without the option
(`--relay` on an agent overrides it). Give `--relay` every time the control
plane starts (in its service definition); repeat it for more than one.
Address lookup still publishes the signed address records to n0's DNS;
on a LAN with no internet, `--net local` turns relays and lookup off.

### Run the agent, the control plane and the dashboard as services

`pumasi agent join` runs in the foreground. To keep a machine in the
cluster across reboots, install the agent as a service instead:

```sh
sudo pumasi service install --ticket pumasijoin... -- --allow-microvm
pumasi service status
```

| OS | As root / administrator | Otherwise |
| --- | --- | --- |
| Linux | systemd unit `/etc/systemd/system/pumasi-agent.service`, starts at boot | `systemctl --user` unit; lingering is enabled so it also starts at boot |
| macOS | LaunchDaemon `/Library/LaunchDaemons/pumasi.agent.plist`, starts at boot | LaunchAgent, starts at login |
| Windows | Windows service `pumasi-agent` (automatic start, restarts on failure) | `--user` (1.27): the agent runs as you, starting when you sign in |

`--ticket` joins on the first start; without it the machine must have
joined before. Options after `--` are passed to `pumasi agent start`.
Logs go to the journal on Linux and to `~/.pumasi/logs/agent.log` on macOS
and Windows, which rotates at 10 MiB (`PUMASI_LOG_MAX_MB`) keeping three
old files (1.27); `pumasi service logs [agent|cluster|ui] [-f] [-n N]`
shows either. Windows services also write the Event Log (Application,
source `Pumasi`): starts, stops, failures, upgrades and rollbacks.
`pumasi service uninstall` removes the service; the machine
stays a member (`pumasi remove-node` revokes it).

**A Windows agent without administrator (1.27).** `pumasi service install
--user --ticket ... -- --allow-webgpu` runs the agent as the signed-in
user from their `Run` key: it starts when they sign in (a console window
may flash) and runs only while they are signed in, which suits WASM,
WebGPU and microVMs where the Windows Hypervisor Platform is already on.
It restarts after an upgrade or a crash like the service. `service
status`, `set`, `restart`, `logs` and `uninstall` find it (with `--user`,
or without a flag when it is the only agent installed).

The options are kept in `agent.toml` in the agent's home, and the service
reads them each time it starts. See them and change them without
reinstalling (and without the join ticket):

```sh
pumasi service status                 # ... options:  --allow-docker --name den
sudo pumasi service set -- --allow-webgpu --no-allow-docker --slots 6
```

`service set` changes only what it names, keeps the rest, checks the
result the way `agent start` would, and restarts the service. `--NAME
[VALUE]` adds or replaces an option, `--no-NAME` takes it out, and
`--dry-run` shows the result without changing anything. `service set
cluster` and `service set ui` do the same for the other two services
(`control-plane.toml` and `ui.toml`). A service installed by a release
before 1.4 keeps its options in the service definition; `service status`
says so, and the first `service set` moves them to the file. On Windows
this needs no reinstall and no reboot. After that the service needs
pumasi 1.4 or later, so roll a machine back to an older release only by
reinstalling its service with that release.

The control plane and the dashboard (or the remote API) install the same
way, so the cluster comes back after a reboot of its first machine:

```sh
sudo pumasi --home ~/.pumasi service install cluster -- --name homelab
sudo pumasi --home ~/.pumasi service install ui -- --api-only
pumasi service status          # every Pumasi service on this machine
```

- `cluster` runs `pumasi cluster start` (service `pumasi-cluster`, label
  `pumasi.cluster`) and adds `--no-token`, so no join ticket lands in the
  log at every start; make them with `pumasi token`. Stop a `cluster
  start` running in a terminal first.
- `ui` runs `pumasi ui` (service `pumasi-ui`) on 127.0.0.1:7400 unless
  `--listen` says otherwise, without opening a browser. The dashboard's
  sign-in link is written to `~/.pumasi/ui.url` when it starts. For the
  dashboard and the API behind a Cloudflare Tunnel on one name, use
  `service install ui -- --login-only --public-url https://pumasi.example.com
  --real-ip-header CF-Connecting-IP` ([docs/api.md](docs/api.md), "Put it
  on the internet").
- A system service of these two runs as the owner of the home (`User=`
  in systemd, `UserName` in launchd), so the admin ticket it writes stays
  yours. Give `--home` before `service install`: under `sudo`, Pumasi uses
  root's home unless told otherwise. On Windows they run as LocalSystem;
  `pumasi-cluster` gets a firewall rule like the agent's.
- `pumasi service uninstall cluster` (or `ui`) removes one; the cluster's
  data stays.
- `sudo pumasi service restart` (Windows: an administrator PowerShell,
  no `sudo`) stops and starts every Pumasi service on the machine, the
  control plane first; `service restart cluster` (or `ui`, `agent`) does
  one. Agents and the dashboard find a restarted control plane again by
  themselves, and it gives the tasks that were running to nodes again.
  Restarting an agent stops its tasks. The service managers' own commands
  work too (`systemctl restart pumasi-cluster`, `launchctl kickstart -k
  system/pumasi.cluster`, `Restart-Service pumasi-cluster`). A service
  that does not stop when asked to is ended: by systemd after 30 s, by
  launchd after its 20 s, and on Windows, whose service manager would
  wait for ever, by itself after 30 s.

On macOS, `curl ... | sudo sh -s -- --ticket ...` installs the agent as a
LaunchDaemon that runs as root with its state in root's home; the script
runs `pumasi vm setup` first when the options include `--allow-microvm`.
Use `sudo` for later commands about that agent (`sudo pumasi vm setup`,
`sudo pumasi service status`). An agent installed this way by 1.1.0 or
earlier keeps its state in `~/.pumasi`, owned by root.

### Upgrading every agent at once

From wherever the admin ticket is (or with the Upgrade button on the
dashboard's Nodes page, or `POST /api/v1/upgrade`):

```sh
pumasi upgrade latest --check     # the newest release and each node's version
pumasi upgrade latest --wait      # or --version v1.3.0
pumasi upgrade latest --canary imac --canary-soak 1h   # imac first, the rest an hour later
```

With `--canary NODE|SELECTOR` (1.7) those nodes upgrade first, and the
others follow once the canaries run the new binary, have finished
`--canary-tasks` tasks cleanly and `--canary-soak` (default 30m) has
passed. A canary that fails to install or reports a node error halts the
rollout until `pumasi upgrade promote [NODE...]` (more nodes, or all) or
`pumasi upgrade cancel`; `--canary-hold` always waits for promote. The
Upgrade panel picks canaries with checkboxes and shows their state.

The control plane downloads, from the GitHub release, the binary of every
platform its nodes run, checks each against the release's `SHA256SUMS`,
its executable header (platform) and its build marker (version), and
rolls them out as below. Nodes already on that version or newer are left
alone. The control plane and the dashboard watch their binary: once the
rollout has settled they restart into the new version by themselves
(`--no-follow-binary` turns that off; signed-in browsers stay signed in, since 1.7).
On a machine whose agent is a member, the agent installs that binary; on
a machine that runs only the control plane (no agent, or one removed with
`pumasi remove-node`), the control plane fetches the release for its own
platform too and installs it itself. `pumasi cluster start --release-source
URL` points it at another GitHub releases page.

To roll out binaries you have (another build, or a control plane without
internet access), download them and roll them out yourself:

```sh
pumasi upgrade rollout pumasi-linux-x86_64 pumasi-macos-aarch64 pumasi-windows-x86_64.exe --wait
pumasi upgrade status
```

```
PLATFORM         VERSION              SHA256
linux/x86_64     0.4.0                3f94db2f1a61...

NODE         NAME             PLATFORM         VERSION              BINARY         STATE
1634691880   desktop          linux/x86_64     0.4.0                3f94db2f1a61   current
8a1c0e55d2   bobs-pc          linux/x86_64     0.3.0                a82335740e93   opted out
```

The platform and version are read from each file. The control plane signs
each binary with the cluster key; an agent installs only a binary signed by
the cluster it joined, for its own platform, with the signed size and
SHA-256, and only after the new binary starts (`--version`). Your machines
accept upgrades by default (`--no-auto-upgrade` opts out); someone else's
machine only if its owner starts the agent with `--auto-upgrade`. Idle nodes
upgrade right away, busy ones stop taking new tasks one at a time. The agent
restarts in place; if the cluster rejects the new binary, it cannot reach
the cluster for 5 minutes, or it keeps crashing, the agent puts the
previous binary back and reports the failure in `pumasi upgrade status`.
The control plane follows by itself (1.13): once the agents are done it
installs the rollout's binary for its platform and restarts into it,
replicas one at a time and the leader last, and puts its previous binary
back if the new one does not become healthy within 5 minutes; `pumasi
upgrade status` lists each control plane's version and state. A binary
with a newer protocol still needs the control plane upgraded first, by
hand (stop it, replace the binary, start it): the rollout refuses it
without `--force`, since its agents could not reconnect. A rollout stays on until `pumasi upgrade cancel` but never
downgrades: a node already running a newer version keeps it.

### The cluster file store

The control plane keeps a content-addressed file store (iroh-blobs, BLAKE3)
in `~/.pumasi/cluster/blobs`. Datasets are named and versioned; a version
that repeats files of another stores them once.

```sh
pumasi store put corpus texts/ extra.csv --account alice   # corpus@1; only missing data is sent
pumasi store ls                                            # latest version of each dataset
pumasi store get corpus@1 -o corpus/                       # resumes after an interruption
pumasi store rm corpus@1                                   # space comes back once no job uses it
pumasi store usage                                         # bytes per account, quotas, disk use
pumasi store quota alice 100G
```

A job reads datasets with `store:` entries in `files` and can write its
outputs to a dataset:

```toml
name = "tokenize"
module = "tokenize.wasm"
shards = 16
files = ["store:corpus/part-{shard:02}.txt", "store:vocab@2"]  # under /input/corpus/, /input/vocab/
args = ["/input/corpus/part-{shard:02}.txt"]
output = "store:tokens"            # every task's /output becomes dataset tokens@N
```

`store:NAME[@VERSION][/PATH]` mounts a dataset (or one file or directory of
it) at `/input/NAME/`; `{shard}` in it gives each task its own part, so a
large dataset is read in pieces by many nodes. Nodes fetch what their tasks
mount into a local cache (`--store-cache`, 20 GiB by default, least
recently used first), from other nodes that already have it when they can
and from the control plane otherwise, and pick up an interrupted download
where it stopped. Every piece is checked against its BLAKE3 hash. Since
1.18 node labels can set the cache instead: `cache=50G` for its size and
`cache.account=10G` for each account's share; eviction takes an account
over its share first and keeps what queued jobs will mount for last.
Private images are pulled from the registry once and kept in the store
for the next jobs (32 images, a week after their last use).

Inputs and outputs no longer have to fit in a message: `pumasi run` sends
local `files` over 16 MiB through the store, and a task's `/output` over
32 MiB goes to the store instead of the report (all of it does with
`output = "store:..."`). When the job ends its stored outputs become dataset
`job-<id>` (or the named one), and `pumasi run` and `pumasi job --out`
download them; `pumasi store get --job <id>` does too.

Storage is billed in CU per GiB-month to the account that owns the data, at
the rate of the control plane's disk class (`cluster start --storage-class
hdd|ssd|nvme`; `prices set --storage-hdd-gib-month`,
`--storage-gib-month` for SSD, `--storage-nvme-gib-month`), and downloads
with `store get` as egress. `prices set --default-quota 50G` caps every
account without its own quota.

**Copies on other machines (1.8).** Every dataset version is kept on 2
copies by default: each control plane replica counts as one, and the rest
go on your own nodes labelled for storage, each within a quota. A write
(`store put`, an S3 upload, a job's output dataset) is acknowledged once
it is on as many copies as the cluster can make, so losing the control
plane's disk no longer loses the datasets:

```sh
pumasi node label nas storage=500G       # keep copies here, up to 500 GiB (storage=yes: up to 90% of the disk)
pumasi store copies --default 3          # copies of every version, control planes included
pumasi store copies corpus 1             # this dataset needs only the control plane's copy
pumasi store replicas [corpus]           # where each version is, and each storage node's quota and use
pumasi store scrub [NODE]                # read every copy back and check its hashes now (also weekly)
```

Only owner nodes (trusted, not providers) keep copies. A storage node
that is removed, or offline longer than `cluster start
--replica-repair-after` (6 hours), has its copies made again elsewhere;
a scrub that finds damage drops the bad copy and fetches a good one, and
if the control plane itself lacks a version (a lost or emptied `blobs`
directory) it fetches it back from the nodes. Damage and repairs show up
in `pumasi events` and on the dashboard's Storage page.

**S3 gateway (1.8).** `pumasi ui` serves an S3-compatible API at `/s3`:
buckets are datasets, objects are the files of their latest version, so
`aws s3`, rclone and boto3 read and write the store. Keys act as the
ticket they were made with (a submitter's key writes only its account's
datasets, a viewer's only reads):

```sh
pumasi s3 create-key --label laptop     # access key id and secret, shown once
aws configure set default.s3.addressing_style path
aws --endpoint-url http://127.0.0.1:7400/s3 s3 cp results.csv s3://corpus/
rclone sync data/ pumasi:corpus         # rclone: type s3, provider Other, endpoint .../s3
pumasi s3 keys / pumasi s3 revoke-key PUMA...
```

GetObject (ranges), HeadObject, PutObject, CopyObject, DeleteObject(s),
ListObjects (v1 and v2), ListBuckets, CreateBucket, DeleteBucket (empty
only) and multipart uploads work, with SigV4 headers, presigned URLs and
streamed (`aws-chunked`) uploads. Each write makes a new dataset version
that replaces the one the gateway's previous write made (versions made
with `store put` stay). There are no ACLs, policies, tags, object
versions or object locks, and a key cannot be both a file and a folder
(`a` and `a/b`), since a dataset is a file tree.

**Datasets as folders, retention and sharing (1.26).** `pumasi ui` also
serves the store over WebDAV at `/dav`, which Windows Explorer, macOS
Finder, Linux file managers, davfs2 and rclone mount as a folder you can
read and write: sign in with any name and a ticket as the password, or an
S3 key's id and secret. A top-level folder is a dataset and each write a
new version (replacing the previous WebDAV or S3 write's, so saving again
and again does not pile up versions). `pumasi store mount` prints the
steps for the machine it runs on:

```sh
pumasi store mount                       # WebDAV address and steps for this OS (--create-key for Windows)
pumasi store keep corpus 5,90d           # keep the 5 newest versions and any from the last 90 days
pumasi store keep --default 10           # the cluster's retention for datasets without their own
pumasi store pin corpus@3                # kept whatever the retention says
pumasi store prune [corpus] [--dry-run]  # apply retention now (it also runs every minute)
pumasi store share corpus lab [--write]  # account lab mounts, downloads, reads it (and adds versions)
pumasi store cache corpus 10G            # at most 10G of each node's cache
pumasi store images --max 16 --days 3    # the private image cache (admin)
pumasi store settings [corpus]
```

The latest version and pinned versions always stay. A job's own output
dataset (`job-<id>`) goes when `--keep-jobs` forgets the job, unless
pinned. A shared dataset reaches the other account everywhere (jobs'
`store:` mounts, `store get`, S3, WebDAV), and versions it writes with
`--write` are the owner's and billed to the owner; without a share it is
refused. The same settings go in `cluster.toml`:

```toml
[datasets.corpus]
keep = { versions = 5, days = 90 }
cache = "10G"
share = ["lab"]
share_write = ["partner"]
```

**Private images.** Store a registry login as a cluster secret and jobs can
use images from that registry, with Docker and in microVMs:

```sh
pumasi secret set registry/ghcr.io 'user:token'     # or read from stdin
pumasi secret ls                                    # names only, never values
```

The control plane pulls the image into the file store and nodes load it
from there, so the login never leaves the control plane, and nodes share
image layers with each other instead of each pulling them.

### Cluster management

Tell the scheduler where jobs may run, what matters most, and how much each
account may use, the way you would in Kubernetes, without leaving the CLI.

**Labels and selectors.** Every node has built-in labels (`name`, `os`,
`arch`, `role`, `account`, `executor`, `gpu`, `gpus`, `disk`) and any you
give it. A job's `selector` keeps it on nodes that match:

```sh
pumasi label desktop zone=home tier=fast      # `zone-` removes a label
pumasi get nodes -l 'os=linux,disk=nvme|ssd'
```

```toml
# job.toml
[selector]
os = "linux"
disk = ["nvme", "ssd"]           # any of these
gpu = "!amd"                     # anything but
zone = true                      # has the label at all (false: does not)
```

**Taints.** A tainted node takes only jobs that tolerate the taint, so you
can keep the GPU box for GPU work (`pumasi taint desktop gpu-only`, then
`tolerations = ["gpu-only"]` in the jobs that may go there; `key-`
removes a taint).

**Cordon and drain.** `pumasi cordon NODE` stops new work from going to a
node, `pumasi drain NODE` also moves its running tasks elsewhere (they do
not count against the job's attempts), and `pumasi uncordon NODE` brings it
back, for example after maintenance.

**Priorities and preemption.** `priority = 10` in job.toml (or `pumasi run
--priority 10`, from -1000 to 1000, default 0) puts a job ahead of lower
ones in the queue. When no node has room, a higher-priority task stops the
fewest and least important running tasks it needs; they go back to the
queue without losing an attempt.

**Quotas.** Each account can be capped in running tasks, GPUs, CU spent in
any 24 hours, the highest priority it may use and file store space. Work
over a quota waits in the queue until the account is back under it.

```sh
pumasi quota alice --slots 8 --gpus 1 --cu-per-day 50 --max-priority 10 --storage 100G
pumasi quota                                   # every account's limits and usage
pumasi quota alice --add-images 'node:22-slim' # one more allowed image, the rest kept
```

The dashboard's **Accounts** page shows and edits the same quotas and job
policies, and `PATCH /api/v1/accounts/NAME/policy` changes only the fields
it is given ([docs/api.md](docs/api.md)).

**Role tickets.** Give people their own tickets instead of the admin one.
A `submitter` ticket works with one account's jobs, schedules and datasets
and sees only those; a `viewer` ticket only reads. Tickets can expire and
be revoked; they save it with `pumasi login`.

```sh
pumasi access create "alice laptop" --role submitter --account alice --ttl 90d
pumasi access ls
pumasi access revoke "alice laptop"
pumasi whoami
```

A submitter cannot remove nodes, change prices or quotas, read other
accounts' jobs or mount their datasets, and its jobs run at priority 0
unless its account's `max_priority` allows more. `pumasi whoami` (and
`GET /api/v1/whoami`) shows a submitter its account's quota and job
policy, so it can see which images and executors it may use.

**Gangs, spreading and affinity (1.9).** In job.toml, `gang = true` starts
all of a job's tasks together or none (when one has to move, the others
stop too and they start again together), `spread` puts tasks on
different nodes or label values, and `affinity` keeps them next to or away
from another job of the same account:

```toml
gang = true
spread = { by = "zone", max = 2 }             # or spread = "node": prefer, don't cap
affinity = { near = ["db"], away = ["batch"], by = "node" }
```

`pumasi job ID` and the job's page say why such a job waits.

**CPU and memory quotas (1.9).** Besides task counts, an account can be
capped in the whole CPUs and memory its running tasks hold (a WASM task
holds one CPU), and in what it holds on the nodes a label selector picks:

```sh
pumasi quota alice --cpus 16 --memory 64G --label-quota "zone=office slots=4 cpus=8 memory=16G"
```

**Caps per job (1.19).** Quotas cap the account as a whole; caps per job
cap each of its jobs, whoever submits it (the admin too): the CPUs and
memory one task may ask for, refused at submission, and what one job may
spend. A job that has spent its CU cap fails its tasks that have not run
yet and lets the running ones finish:

```sh
pumasi quota alice --max-job-cpus 8 --max-job-memory 32G --max-job-cu 20
```

**Checkpoints (1.9).** With `checkpoint = true` (or `{ grace = "1m" }`),
a task that has to move (preemption, `pumasi drain`, a machine paused
with `--on-pause requeue`, a machine going to sleep) gets SIGTERM and its
grace period (30 s by default) instead of being killed. Whatever it wrote
to `/checkpoint` (`$PUMASI_CHECKPOINT`) goes to the file store, and its
next run, on any node, starts with it there. Docker, microVM (since 1.14:
the guest passes SIGTERM and the grace period on, and `/checkpoint`
crosses the VM's disks) and WASM tasks can checkpoint (a WASM task is
stopped at once with what it saved so far);
[`examples/checkpoint`](examples/checkpoint) resumes a long computation.
With `checkpoint_every = "15m"` (1.21, Docker and WASM) the task is also
asked for one on that period: the agent puts a file named
`.pumasi-checkpoint` in `/checkpoint`, the task saves its state and
deletes the file, and the agent stores the directory, so a machine that
dies without notice loses at most that period.

**Retries, reruns and suspended jobs (1.21).** `retries = 3` in job.toml
tries a task again when it exits non-zero, runs out of memory, times out
or cannot be started (`retry_on = ["exit:75", "oom"]` narrows it), after
`retry_delay` (10 s by default, doubling) and on another node when one
can take it; the task sees which retry it is in `PUMASI_RETRY`. `pumasi
job ID` lists each attempt with what it used (CPU time, peak memory,
disk and network, as its node measured them) and points out tasks that
asked for far more memory or CPUs than they used.

```sh
pumasi job rerun JOB_ID --failed       # the failed and cancelled tasks, same job id
pumasi job rerun JOB_ID --task 3 --task 17
pumasi job suspend JOB_ID              # queued tasks wait, running ones go back to the queue
pumasi job resume JOB_ID
```

**Schedules and dependencies.** A job can run on a cron schedule, in the
control plane's local time or in any time zone (`--tz Asia/Seoul`, or
`tz` in cluster.toml), and skips a run while the previous one is
still going (`--overlap` allows it). `after` holds a job until the jobs it
names have succeeded, and fails it if one of them fails.

```sh
pumasi schedule add nightly job.toml --cron "0 3 * * *" --tz Asia/Seoul --account alice
pumasi schedule ls
pumasi run merge.toml --after JOB_ID      # or after = ["JOB_ID"] in job.toml
```

**Declarative config.** Keep labels, taints, cordons, quotas and schedules
in one file (see [`examples/cluster.toml`](examples/cluster.toml)) and apply
it; applying it again changes nothing. `--dry-run` shows the changes first,
`--prune` also removes schedules, webhooks and silences the file does not
list. A schedule without `job` (1.15) keeps the job it has.

```sh
pumasi apply -f cluster.toml --dry-run
pumasi apply -f cluster.toml
```

```
node desktop: labels {} -> {tier=fast,zone=home}, taints [] -> [gpu-only]
account alice: quota none -> slots 8, gpus 1, 50 CU/day, priority <= 10, storage 100.0 GiB
schedule nightly-wordcount: created (0 3 * * *)
```

`pumasi get nodes|jobs|accounts|schedules|access [-o json]` lists them and
`pumasi describe node|job|account|schedule NAME` shows one in detail.

### Monitoring and alerts

Every agent reports its CPU, memory, the disk under its data directory,
network traffic, the hottest temperature sensor and each GPU's use, VRAM,
temperature and power every 5 seconds. GPUs of every vendor report use and
memory: NVIDIA through NVML, AMD and Intel through sysfs and DRM fdinfo on
Linux, Apple and AMD GPUs in Macs through IOAccelerator statistics, and any
GPU on Windows through the GPU Engine performance counters. Windows nodes
read temperatures through WMI (ACPI thermal zones, and
[LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor)'s
sensors while it runs, which most desktop boards need; see
[Windows temperatures](#windows-temperatures) for the other monitors 1.17
reads). Macs (1.14) read the
CPU die and GPU temperatures and GPU power from the SMC on Intel Macs and
from the HID sensors and IOReport on Apple Silicon. On Linux (1.15), AMD
and Intel discrete GPUs report their temperature and power from hwmon,
Intel's integrated GPUs the CPU package's temperature and RAPL's `uncore`
power, and Windows reports a GPU's temperature when its driver gives one
(WDDM 2.4). The CPU package power comes from the SMC or IOReport on Macs
and from RAPL on Linux (readable by root only on most distributions;
from 1.22 `sudo pumasi service rapl --add-user USER` lets an agent run
as that user read it, and `service install` of a system agent writes the
same udev rule); `pumasi sensors --raw` shows what a machine reads. The
control plane keeps them for 7 days (`--metrics-retention`): 10-second
steps for the last hour, 1-minute steps for a day, 10-minute steps after
that, all of them kept across a restart. `--keep-metrics 365d` (1.22)
also keeps one point an hour for that long, for `pumasi metrics --since
90d`.

```sh
pumasi top                     # every node, the queue and firing alerts, live
pumasi metrics desktop --since 24h
pumasi logs JOB_ID -t 3 -f     # a task's stdout and stderr while it runs
pumasi events -f               # nodes coming and going, jobs finishing, alerts
```

```
2026-11-05 14:02:11  runs: 5 running, 37 queued (p10: 5, p0: 32), 2 jobs waiting, 0 held by quotas   alerts: 1
since the control plane started: 412 runs succeeded, 3 failed, 2 preempted, 0 check mismatches

NODE             STATE    TASKS   CPU  LOAD              MEMORY  DISK            NET IN / OUT   TEMP            GPU
desktop          online     4/8   87%   6.1   21.3 GiB/31.2 GiB   62%  1.2 MiB/s / 88.0 KiB/s   71°C   97% 18.1 GiB
laptop           online     1/4   24%   1.0    9.8 GiB/16.0 GiB   41%  12.0 KiB/s / 3.1 KiB/s   52°C              -
old-mac          offline    0/2
```

Task output reaches `pumasi logs -f` within a second, microVM tasks
included (from 1.6 agents; older ones show a microVM task's output when it
finishes; before 1.15, only its first MiB of each stream).

**The network between nodes.** Agents measure each other now and then
(five round trips and a 1 MiB transfer over the same iroh connections,
one pair every 20 seconds, at most 16 MiB a minute into any agent).
`pumasi net` shows the matrix, the dashboard's node list too, and a node
that fetches from the file store tries the closest other node's cache
first. From 1.15 each agent also measures the control plane's file store,
the matrix's last column. `pumasi cluster start --net-probe-every 1m` (or `off`) changes the
pace.

```
round trip (row: from, column: to; store: the control plane's file store)
                  desktop     laptop    old-mac      store
desktop                 -     1.2 ms     3.4 ms     0.9 ms
laptop             1.1 ms          -     3.9 ms     1.4 ms
old-mac            3.3 ms     4.0 ms          -     3.0 ms
```

**Electricity and heat (1.22).** Agents integrate each run's power (the
CPU package's, shared among the node's runs by CPU time, and its GPUs')
into watt-hours, which `pumasi job`, the dashboard and the API show with
each attempt. Give a node what its electricity costs and the control
plane counts, per local day, the energy it measured, its cost and the CU
the node's runs were worth and earned; a temperature limit keeps new
tasks off a node that stays over it for a minute (with the agent's
`--on-pause requeue` its running tasks move too). Before joining,
`pumasi bench --estimate --price 120` says what a machine would earn per
hour at full load and what its power would cost.

```sh
pumasi node set gpu-pc --electricity-price 120 --cheap-hours 23-07@80 --max-temperature 85
pumasi energy --days 7            # per node; --by-account sums them
pumasi bench --estimate --price 120 --watts 350
```

```
DAY        NODE                 ENERGY  HOURS        COST     WORTH    EARNED   WON/CU  RUNS
2026-11-18 gpu-pc             2.35 kWh   24.0     248 won     48.00      12.5      5.2    31
```

The same settings go in `cluster.toml` under `[nodes.NAME]`
(`electricity_price`, `cheap_hours`, `max_temperature`), and the
dashboard's Nodes page shows the days and edits each node's settings.

**Prometheus and Grafana.** `pumasi cluster start --metrics-addr
127.0.0.1:9464` serves `/metrics` in the Prometheus text format: node
metrics, the queue by priority, runs and preemptions, check mismatches,
firing alerts, account balances and the file store's size. It is off
unless you give the address; `--metrics-token` (or
`PUMASI_METRICS_TOKEN`) requires `Authorization: Bearer TOKEN`. See
[`examples/prometheus.yml`](examples/prometheus.yml) and the Grafana
dashboard in [`examples/grafana`](examples/grafana).

**Alerts.** The control plane watches for a node offline for a minute, half
the runs of the last 15 minutes failing, a disk (a node's or its own) 90%
full, a sensor at 90 °C, a benchmark 25% slower than the node's last one, a
drive failing SMART and a check run disagreeing with a provider. Change the
thresholds or turn rules off, and send alerts to Slack, Mattermost, Discord,
Telegram, ntfy, email (1.22) or any URL that takes JSON; each alert is
sent when it starts and when it clears. The offline, disk and temperature thresholds can differ per node or
label, a firing alert can be sent again every few hours, and a silence
keeps alerts quiet while you work on a machine (they still show as firing).

```sh
pumasi alert set --node-offline 2m --disk 85% --temperature off
pumasi alert set --on laptop --node-offline off       # the laptop comes and goes
pumasi alert set --on gpu=nvidia --temperature 85     # per label
pumasi alert set --repeat 4h --resolved off
pumasi alert silence node_offline --on old-mac --for 3h --comment "new disk"
pumasi alert unsilence 3f2a                            # ends it early (id from alert ls)
pumasi webhook add ops https://hooks.slack.com/services/...   # sends a test alert
pumasi webhook add phone https://ntfy.sh/my-cluster-7f3a     # ntfy (1.22)
pumasi webhook add tg "https://api.telegram.org/bot<TOKEN>/sendMessage?chat_id=<ID>"
pumasi webhook add mail "smtp://me:app-password@smtp.gmail.com:587?from=me@gmail.com&to=me@gmail.com"
pumasi alert ls
```

Telegram needs a bot (from @BotFather) and the chat's id; ntfy takes a
topic on ntfy.sh or your own server (`https://user:password@ntfy.example.com/topic
--format ntfy`); email goes over STARTTLS on `smtp://` (port 587 by
default; a relay on the control plane's own machine may skip TLS) or TLS
on `smtps://` (465), with `AUTH PLAIN` or `LOGIN` when the URL has a user.

The dashboard's Events page shows all of it, and admins edit the rules,
repeat and resolved notices and webhooks there, add and end silences and
send a test notice to a webhook.

**Alerts on your phone, without a chat service (1.23).** Install the
dashboard as an app (on an iPhone: open it over HTTPS in Safari, Share →
Add to Home Screen, then open it from the Home Screen; Android's Chrome
offers to install it), go to Events and press "Turn on notices on this
device". Alerts then arrive as the phone's own notifications (Web Push,
encrypted for that device). The dashboard must be reached over HTTPS:
through `pumasi tunnel` or behind TLS. Each device is a webhook of format
`webpush`; remove it to stop.

Both can also live in `cluster.toml` (`[alerts]` and `[webhooks.NAME]`,
with `url_env` to keep the URL out of the file), and from 1.15 so can the
per-node thresholds and silences, which `apply --dry-run` shows line by
line:

```toml
[alerts]
repeat = "4h"

[alerts.nodes.laptop]              # by name
node_offline = "off"

[alerts.labels."gpu=nvidia"]       # by selector
temperature = 85

[silences.old-mac-disk]
rule = "node_offline"
nodes = "name=old-mac"
until = 2026-12-01T09:00:00        # this machine's time zone; at most 90 days
comment = "new disk"
```

```
alerts: repeat once -> every 4h
alerts on name=laptop: node_offline off
alerts on gpu=nvidia: temperature 85 °C
silence old-mac-disk: created, until 2026-12-01T00:00:00Z
```

Applying the file again finds the same silence by its name; one the file
no longer lists stays until it ends, unless you pass `--prune`. The Korean
dashboard shows events and alerts in Korean (from a 1.15 control plane;
older events stay in English).

### Windows temperatures

Windows has no API for CPU temperatures; reading them takes a kernel
driver, and Pumasi ships none. Without help an agent reports only the ACPI
thermal zones the firmware fills (rare on desktop boards). To get CPU
temperatures, run one of these hardware monitors on the machine; the
agent reads whichever runs, no option needed (1.17):

| Monitor | What to turn on | Notes |
| --- | --- | --- |
| [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) | run it as administrator once, then Options → "Run On Windows Startup" | open source; its WMI sensors (`root\LibreHardwareMonitor`) |
| [HWiNFO](https://www.hwinfo.com/) | Settings → "Shared Memory Support", and its own "Auto Start" | free for personal use; the free version turns shared memory off after 12 hours until it is turned on again |
| Open Hardware Monitor | as LibreHardwareMonitor | the older project LibreHardwareMonitor came from; for machines that still have it |

These start with a sign-in, so a machine nobody has signed into since it
booted reports only its thermal zones. `pumasi sensors --raw` lists every
source and reading, which shows whether the agent sees the monitor; the
sensors that say how far a core is from its limit ("Distance to TjMax")
are left out, since they are not temperatures. Since 1.17 an agent that
does not run as administrator also reads the thermal zones (through the
"Thermal Zone Information" counters).

### Control plane replicas and backups

One control plane is a single point of failure: while it is down, nothing
is scheduled and no CU move. Run it on three machines (or five) instead,
and the cluster keeps going when any one of them (two of five) dies:

```sh
pumasi ha invite                  # on the control plane: prints a replica ticket
pumasi cluster replica <TICKET>   # on each new control plane machine
pumasi ha status                  # who leads, who votes, how far each has the log
```

The replicas keep the control plane's whole state (members, the queue,
jobs and tasks, the CU ledger, receipts, the file store's metadata,
settings) in step over Raft. One of them leads and does the work; the
others follow, and when the leader dies they elect a new one within a few
seconds. It loads the state everything agreed on and carries on: nodes
and the CLI reconnect to it on their own, tasks that were running are
placed again, and nothing is paid twice, because a charge or a payout is
one entry that every replica applies or none does. A replica that comes
back catches up from the others. A leader cut off from the majority
stops scheduling within 3 seconds, so two leaders never run at once.

Join and admin tickets made after `ha invite` list every replica, so hand
out new ones (`pumasi token`, `pumasi access create`) once the replicas
are up. Agents learn about new replicas from the leader by themselves.
Restart a replica with `pumasi cluster start`; `pumasi ha remove ID`
takes one out for good. A majority must be up, so use 3 or 5 replicas,
not 2 or 4.

Back up the state at any time, from anywhere your admin ticket works:

```sh
pumasi backup pumasi-2026-11-05.backup
pumasi cluster restore pumasi-2026-11-05.backup   # on a fresh machine, then `pumasi cluster start`
```

The file is a consistent copy (taken in one transaction) of the state and
the cluster key, and nodes and tickets know the control plane by that key,
so they reconnect to the restored control plane on any machine (with
`--net local`, only at the old address). To move a running control plane
to another machine, move its `cluster` directory instead
([operations guide](docs/operations.md), "Move the control plane to
another machine"). It holds the cluster key, the admin
secret and the cluster's secrets: keep it like the admin ticket. The
file store's data (`~/.pumasi/cluster/blobs`) is not in it; copy that
directory too. A restore makes one control plane; add replicas again with
`pumasi ha invite`.

### Web dashboard

```sh
pumasi ui            # opens http://127.0.0.1:7400/login?token=... in your browser
```

`pumasi ui` runs the dashboard on your own machine and talks to the
cluster over the same connection as the CLI, so the control plane opens no
port and it works from anywhere your ticket works (`pumasi login`). It is
part of the binary: no Node, no separate install. The pages:

- **Overview**: nodes online, running and queued tasks, active jobs, GPUs
  in use, firing alerts, recent jobs and events, refreshed every few
  seconds.
- **Nodes**: each node's state, CPU, memory, disk, temperature and GPUs;
  one node's charts over an hour, a day or a week (pushed by the control
  plane as each sample arrives, 1.15) and its CPU package power, its benchmark and GPUs, its labels and taints, when it takes
  tasks (slots, CPU share, hours, idle minutes, AC power: written to the
  agent's `agent.toml`, which restarts with them once idle), buttons to
  cordon, drain, benchmark again or remove it, and the Upgrade panel with
  canary rollouts.
- **Jobs**: submit a job (paste a job.toml, attach its files or a
  folder), follow each task's stdout and stderr live, cancel, download one
  output file or all of them as a zip, and the signed receipts (the
  `pumasi verify-receipts` format). Each task shows the node it ran on by
  name and how long it waited, fetched inputs, pulled its image, ran and
  stored its output.
- **Storage**: datasets and their versions, usage against quotas, upload a
  folder as a new version, download one as a zip.
- **CU**: balances and the ledger; admins grant and pay out.
- **Accounts**: each account's quota, what it uses now and its job
  policy (allowed images and executors, network, timeout, GPUs per task,
  selector, tolerations); admins edit them in a form.
- **Invites**: join tickets with the install commands, provider invites,
  and access tickets for people.
- **Prices** (admins edit them), **Schedules** (add a cron schedule from
  a job.toml and its files, run now, remove) and **Events** (alert rules,
  webhooks and silences, edited in place).
- **Settings**: the browsers signed in, with Revoke; the cluster's
  secrets (1.15: add, rotate with a new value, remove; a value is never
  shown again); and a `cluster.toml` editor that previews what `apply`
  would change before applying it, with the per-node alert thresholds and
  the schedules (1.15: change a schedule's cron, time zone or overlap; its
  job stays).

Korean and English (the browser's language, or the switch in the header).
The pages work on a phone. Sign-ins are kept by the control plane, so
restarting or upgrading `pumasi ui` keeps everyone signed in (1.7);
`pumasi access sessions` lists them and `--revoke ID` signs one out.

The URL `pumasi ui` prints signs the browser in with your ticket. Anyone
else signs in on the same page with an access ticket (`pumasi access
create`), and sees and may do what its role allows: the control plane
checks every call, as for the CLI. `--login-only` turns the link off;
`--listen 0.0.0.0:7400` serves other machines too (always sign-in only,
over plain HTTP, so put a TLS reverse proxy in front).

The same server has a JSON API under `/api/v1` (status, metrics, events,
jobs with submit, cancel, logs, outputs and receipts, node drain and
cordon, accounts, ledger, datasets, prices, invites, and `POST /api/v1/op`
for any admin call), described by `/api/openapi.json`:

```sh
curl -H "Authorization: Bearer $(cat ~/.pumasi/admin.ticket)" http://127.0.0.1:7400/api/v1/status
curl -H "Authorization: Bearer $TICKET" -F job=@job.toml -F files=@model.wasm http://127.0.0.1:7400/api/v1/jobs
```

### Using the cluster from anywhere (HTTP API)

Scripts on machines without Pumasi (a laptop at home, a CI job, another
team's service) can submit jobs and fetch results over HTTPS with `curl`.
The admin gives each client a submitter ticket and a job policy for its
account, serves the API alone, and puts it behind a Cloudflare Tunnel, a
reverse proxy or its own certificate:

```sh
pumasi access create "lab scripts" --role submitter --account lab
pumasi quota lab --executors docker --images 'ghcr.io/lab/*' --network deny \
  --max-timeout 30m --max-gpus-per-task 1
pumasi ui --api-only --listen 127.0.0.1:7400 --real-ip-header CF-Connecting-IP
cloudflared tunnel run pumasi          # https://pumasi.example.com -> 127.0.0.1:7400
```

and the client:

```sh
curl -H "Authorization: Bearer $PUMASI_TICKET" -F files=@job.toml -F files=@scene.py \
  https://pumasi.example.com/api/v1/jobs
curl -H "Authorization: Bearer $PUMASI_TICKET" "https://pumasi.example.com/api/v1/jobs/$JOB?wait=60s"
curl -H "Authorization: Bearer $PUMASI_TICKET" -o out.zip "https://pumasi.example.com/api/v1/jobs/$JOB/outputs.zip"
```

- **Job policies** per account: allowed images (patterns or pinned
  digests), executors, no network, a selector added to every job, allowed
  tolerations, the longest timeout and the most GPUs per task. Anything
  else from the account's submitter tickets is refused with `403` and
  the reason. Every
  job records the ticket that submitted it and the digest of each image
  its tasks ran.
- **`--api-only`** serves `/api/v1` and `/api/openapi.json` only, with
  bearer tickets (no pages, no cookies). Ten wrong tickets in a minute
  from one address block it for five minutes (`429`). `--tls-cert` and
  `--tls-key` serve HTTPS directly, or (1.19) `--acme pumasi.example.com`
  gets and renews a certificate from Let's Encrypt by itself (TLS-ALPN-01
  on port 443, or `--acme-challenge http-01` on port 80); on an address
  other than loopback `--api-only` refuses plain HTTP.
- **`?wait=60s`** on a job answers as soon as it finishes (at most 90
  seconds, under Cloudflare's 100; since 1.19 the control plane pushes
  the end instead of being polled, and `logs?wait=` waits for new output
  the same way). **`queue_timeout = "10m"`** in
  job.toml fails a job no node has started in that time, with each node's
  reason, instead of leaving it queued. **`capacity`** in
  `/api/v1/status` (and `pumasi status`) says how many nodes would take
  the account's work right now, per executor and with GPUs, and why each
  other node would not.
- **Before submitting**: `GET /api/v1/whoami` carries the submitter's
  job policy and quota, and `POST /api/v1/jobs?validate=1` runs every
  check of a submission without creating the job: `200` with the nodes
  that would start it now, or the `403` or `400` a real submission would
  get. `capacity` counts only nodes the account's policy can use.
- **Where the time went**: each task of `GET /api/v1/jobs/ID` has
  `node_name` next to `node`, and `queued_ms`, `fetch_ms`, `pull_ms` (0
  when the image was cached), `run_ms` and `upload_ms`. `wall_ms` is
  `run_ms`, and the receipt bills only that; waiting for a node or for an
  image pull costs nothing. `pumasi job ID` prints the same.
- **Account policies over HTTP** (admin ticket): `GET` and `PATCH
  /api/v1/accounts/NAME/policy`. `PATCH` changes only the fields it is
  given, and lists take `{"add": [...], "remove": [...]}`, so allowing
  one more image is one call.
- Agents re-check Docker every 30 seconds, so a Windows machine whose
  Docker Desktop starts late, or stops, is offered Docker work (or not)
  without a restart.

[docs/api.md](docs/api.md) walks through it with curl examples that CI
runs against a real cluster, including the Cloudflare Tunnel setup and
its limits (100 MB request bodies on the free plan).
[`examples/remote-client/pumasi-remote`](examples/remote-client) does
submit, wait and download in one command, and the same page shows how a
Claude Code cloud session (HTTPS proxy only, the ticket added by a
network secret) uses a home cluster this way.

**Blender and other GPU drawing.** CUDA jobs need only `gpus = 1`. Jobs
that draw (Blender EEVEE, OpenGL or Vulkan renderers) add `capabilities
= ["graphics"]` to `[gpu]` and go only to nodes whose Docker GPUs can
draw: `pumasi gpu check --docker-run --image IMAGE` on a node starts a
container and reports CUDA, OptiX and drawing (NVIDIA's EGL and Vulkan
drivers on Linux, Mesa's D3D12 driver on Windows with Docker Desktop),
and the node gets the label `gpu.graphics=true`. On Windows the probe and
graphics tasks get Docker Desktop's `/usr/lib/wsl` read-only, since Docker
Desktop does not put the D3D12 libraries in GPU containers itself
(`--wsl-libs` on the check, `--docker-wsl-libs` on the agent; `auto` means
Windows only). OptiX does not start in Docker Desktop containers, so
Cycles uses CUDA there.
[examples/blender-render](examples/blender-render) renders a scene with
Cycles and with EEVEE.

### Confidential jobs: hidden even from the machine's owner

Every job has a confidentiality tier (`tier` in job.toml):

| `tier` | Runs on | Who can read the job |
| --- | --- | --- |
| `open` (default) | any node that takes the executor | the machine's owner |
| `trusted` | your own machines, and providers you trust (`pumasi trust NODE`) | only owners you trust |
| `confidential` | microVMs in AMD SEV-SNP or Intel TDX on nodes started with `--allow-confidential` | nobody but the job: the node's owner sees only sealed bytes |

A confidential job is a microVM job whose image, command, environment,
input files and mounted datasets never reach the node in the clear. The
control plane pulls the image and seals it and each task's input with
keys only it has. The node boots a VM whose memory its CPU encrypts; the
guest asks the TEE for a signed report that measures the firmware, kernel
and guest init it booted and binds a fresh key and the run's nonce. The
control plane checks the report against AMD's or Intel's certificates,
and releases the keys, sealed to that guest, only when the report is
genuine, current, for this run, and its launch measurement is one an
admin trusts. The guest seals its result the same way; the control plane
opens it before it counts.

```toml
name = "payroll"
image = "ghcr.io/acme/payroll@sha256:..."
executor = "microvm"
tier = "confidential"
files = ["salaries.csv"]
```

```sh
# On a SEV-SNP or TDX server (bare metal: cloud confidential VMs cannot nest):
pumasi agent start --allow-microvm --allow-confidential
pumasi confidential ls                 # TEE nodes, and launch measurements seen
pumasi confidential trust 3f9a1c0b2e7d --note "agent 0.17, OVMF 2025.02, 4 vCPUs"
```

The first confidential task on a new guest (a new agent version, firmware
or vCPU count) fails with "launch measurement ... is not trusted" and the
measurement shows up in `pumasi confidential ls` and on the Nodes page;
trust it once you know it is your guest. The node needs SEV-SNP or TDX
turned on in the BIOS and KVM, QEMU 9.1 or later (TDX: 10.1), and in the
VM directory's `tee/` an OVMF built for it (`OVMF-snp.fd` from the
`AmdSevX64` build, or `OVMF-tdx.fd`) and a guest kernel with the
SEV-SNP or TDX guest drivers and `CONFIG_TSM_REPORTS` (`vmlinuz`).
Confidential tasks have no network and no GPUs, run on x86-64 only, and
keep their root file system, input and output in the VM's encrypted
memory, so the node needs memory for the image (about three times its
compressed size) on top of the task's. Their output is not streamed while
they run. See [docs/architecture.md](docs/architecture.md#phase-16-the-confidential-tier)
for the protocol and what it does not protect.

### Running it for an organization: SSO, audit log, operations

People sign in with the accounts they already have, through OpenID
Connect (Google Workspace, Microsoft Entra ID, Keycloak, Okta) or LDAP
and Active Directory. Rules map their groups, emails or domain to a role,
and each sign-in becomes an access ticket that lasts a session:

```sh
pumasi sso oidc --issuer https://login.microsoftonline.com/<tenant>/v2.0 \
  --client-id ... --client-secret-file oidc-secret --name "Acme SSO"
pumasi sso map group:<admins-group-id> admin
pumasi sso map group:<research-group-id> submitter:research
pumasi sso map domain:acme.com viewer
pumasi ui --public-url https://pumasi.acme.com     # "Sign in with Acme SSO"
pumasi sso device on                               # allow pumasi login --sso (off by default)
pumasi sso ticket                                  # for the CLI: pumasi login --sso <ticket>
```

Every change, refusal, sign-in and node join goes into a tamper-evident
audit log, a hash chain whose head the cluster key signs:

```sh
pumasi audit ls --follow
pumasi audit verify --json > head.json            # keep it elsewhere; later: --against head.json
pumasi audit export --syslog tcp://siem.acme.local:601 --state audit.state --follow
pumasi audit prune --before 365d --save audit-2025.jsonl --yes   # behind a signed checkpoint (1.12)
```

With SCIM (1.12), the identity provider (Entra ID, Okta) tells Pumasi
when someone leaves: `pumasi sso scim token entra` makes the token for
`https://pumasi.acme.com/scim/v2`, and a person deactivated or deleted
there loses every session at once.

`pumasi admin rotate` retires a leaked admin ticket, `pumasi ui` limits
requests per ticket and per address (shared by every dashboard run with
the admin ticket since 1.12), the control plane limits sign-in attempts
per machine, and finished jobs are deleted after `--keep-jobs` (30 days
by default). Behind a company proxy, the CLI and agents reach relays
through `HTTPS_PROXY` (`PUMASI_PROXY`, `PUMASI_CA_FILE`). [docs/operations.md](docs/operations.md)
covers installing, upgrading, backups, the audit log and incident
response; [docs/threat-model.md](docs/threat-model.md) what Pumasi
defends against, including the API exposed to the internet.

## Commands

| Command | What it does |
| --- | --- |
| `pumasi cluster start [--name N] [--net public\|local] [--bind ADDR] [--relay URL] [--metrics-addr ADDR] [--keep-jobs 30d] [--keep-audit 400d]` | Run the control plane. Creates the cluster on first run, keeps state in `~/.pumasi/cluster`. `--relay` uses your own iroh-relay instead of n0's; `--metrics-addr` serves Prometheus metrics; `--keep-jobs` is how long finished jobs are kept (`0`: forever); `--keep-audit` prunes older audit entries hourly behind a signed checkpoint (`0`, the default: never); `--keep-metrics 365d` (1.22) keeps hourly metrics that long. |
| `pumasi token [--ttl 24h] [--uses N]` | Create a join ticket for another machine of yours. |
| `pumasi token ls` / `pumasi token revoke ID\|TICKET` | List the join tickets and invites that can still be used (with the one `cluster start` printed), or cancel one. |
| `pumasi invite <ACCOUNT> [--ttl 7d] [--uses 1] [--allow-docker]` | Invite someone else's machine as a provider earning for `ACCOUNT`. |
| `pumasi agent join <TICKET> [--name N] [--slots N] [--allow-docker] [--allow-microvm] [--allow-confidential] [--allow-webgpu] [--no-gpus]` | Join a cluster and start running tasks. `--allow-docker` also accepts docker jobs, `--allow-microvm` microvm jobs (`--vm-backend firecracker\|qemu`, `--vm-dir DIR`), `--allow-confidential` confidential jobs in SEV-SNP or TDX microVMs, `--allow-webgpu` wasm jobs with GPUs (`--webgpu-software` adds a software rasterizer, for tests). GPUs are offered unless `--no-gpus`. |
| `pumasi agent start [--allow-docker] [--allow-microvm] [--auto-upgrade\|--no-auto-upgrade]` | Reconnect to the cluster this machine joined before (no ticket needed). |
| `pumasi service install [agent\|cluster\|ui] [--ticket T] [--user\|--system] [--dry-run] [-- OPTIONS]` | Run the agent (default), the control plane or the dashboard/API as a service that starts at boot (systemd, launchd, Windows service; on Windows `--user` runs the agent at sign-in without administrator, 1.27). `status [ROLE]` (with the options it runs with), `restart [ROLE]` (without a role every service here, the control plane first), `logs [ROLE] [-f] [-n N]` (1.27) and `uninstall [ROLE]` too. `service rapl [--add-user USER] [--dry-run]` (Linux, 1.22) lets agents not run as root read the CPU's power with a udev rule. |
| `pumasi service set [agent\|cluster\|ui] [--dry-run] -- OPTIONS` | Change the options a service runs with and restart it: `--NAME [VALUE]` adds or replaces, `--no-NAME` removes, the rest stay. |
| `pumasi upgrade latest [--check] [--version TAG] [--wait] [--force] [--canary NODE\|SELECTOR ...]` | Have the control plane download the newest GitHub release (or `TAG`) for every platform in the cluster, check it against its SHA256SUMS, and roll it out; `--check` only shows the newest release and each node's version. `--canary` upgrades those nodes first (`--canary-soak 30m`, `--canary-tasks N`, `--canary-hold`). |
| `pumasi upgrade rollout FILE... [--wait] [--force] [--canary ...]` | Roll new agent binaries out to the nodes, signed with the cluster key. `upgrade status` shows each node (and the canary), `upgrade promote [NODE...]` upgrades more nodes past a canary or all of them, `upgrade cancel` stops offering it. |
| `pumasi vm setup [--guest FILE] [--force] [--gpu-bundle DIR]` | Install the guest kernel, Firecracker (Linux) or QEMU (Windows, as administrator) and the guest init into `~/.pumasi/vm`; `--gpu-bundle` adds the GPU guest kernel and driver for passthrough. |
| `pumasi vm status` | Show what is installed for microVMs and which VM monitor will be used. |
| `pumasi docker setup [--port 2376] [--no-wait] [--new-certificates]` / `docker status` / `docker remove` | Windows, administrator: Docker in a WSL 2 distro Pumasi manages, started at boot by a scheduled task before anyone signs in (no Docker Desktop), which agents with `--allow-docker` use; `status` shows the task, the daemon and its log, `remove` takes it all away (in one go, 1.17); `setup` again repairs it. |
| `pumasi vm run IMAGE [--input DIR] [-e K=V] [--memory-mb N] [--cpus N] [--timeout T] [--network] [-- CMD...]` | Run an image in a microVM on this machine, the way an agent would (`/output` is saved to `pumasi-out/vm`). |
| `pumasi gpu list [--no-bench] [--json]` / `gpu check [GPU] [--docker-run [--image IMAGE] [--wsl-libs auto\|yes\|no]]` / `gpu webgpu [--software]` | This machine's GPUs and their benchmark; `check` says whether Docker and microVMs can use each one and runs the cluster's GPU check locally, and with `--docker-run` starts a container to see whether CUDA, OptiX and drawing (EGL, OpenGL, Vulkan) work in Docker (saved for the agent: `gpu.graphics`); `webgpu` lists the WebGPU adapters wasm jobs can use. |
| `pumasi gpu health [-o json]` / `gpu cordon <NODE> <GPU>` / `gpu uncordon <NODE> <GPU>` | The cluster's GPU health (1.25): cordoned GPUs and the latest Xid, ECC, throttling and PCIe events of the nodes' NVIDIA GPUs; cordon a GPU by hand (no new runs go to it) or clear one. |
| `pumasi store put NAME PATHS... [--account A]` / `get NAME[@V] \| --job ID [-o DIR]` / `ls [NAME]` / `rm NAME[@V]` / `usage` / `quota ACCOUNT SIZE\|none` | The cluster file store: versioned datasets, job outputs, resumable transfers, quotas. |
| `pumasi store replicas [NAME]` / `copies NAME N\|default` / `copies --default N` / `scrub [NODE]` | Copies of each dataset version on control planes and nodes labelled `storage=SIZE`, how many to keep, and checking them against their hashes. |
| `pumasi store keep NAME RETENTION` / `keep --default RETENTION` / `pin NAME[@V]` / `unpin NAME@V` / `prune [NAME] [--dry-run]` | Retention (1.26): `versions=5,days=90`, `5`, `90d`, `all`, `default`; pinned versions stay whatever it says. |
| `pumasi store share NAME ACCOUNT [--write]` / `unshare NAME ACCOUNT` / `cache NAME SIZE\|none` / `images [--max N] [--max-size S] [--days D]` / `settings [NAME]` / `mount [URL] [--create-key]` | Sharing a dataset with another account, its cap in node caches, the private image cache, and mounting the store as a folder over WebDAV (1.26). |
| `pumasi s3 create-key [--label L]` / `keys` / `revoke-key ID` | Access keys for the S3-compatible gateway at `pumasi ui`'s `/s3`, acting as this ticket. |
| `pumasi secret set NAME [VALUE]` / `ls` / `rm NAME` | Cluster secrets; `registry/<host>` logs in to a private registry. |
| `pumasi run job.toml [--account A] [--priority N] [--after JOB] [--output] [--out DIR] [--detach]` | Submit a job and wait for it. Output files are saved to `DIR` (default `pumasi-out/<job id>`). Exit code 0 on success, 2 if any task failed. `--account` picks who pays for provider runs (default `owner`). |
| `pumasi status` | Nodes (role, online, executors, slots, running, checks, billed CPU score, disk class, latency, GPUs) and recent jobs with their cost in CU. |
| `pumasi node <NODE> [--rebenchmark]` | One node's benchmark profile, billed score, GPUs, latency and checks, and (1.20) its score and the disk and memory the cluster timed; `--rebenchmark` asks it to measure again. |
| `pumasi energy [--days 7] [--node N] [--by-account] [-o json]` | Each node's electricity by day (1.22): energy measured, its cost at the node's price, the CU its runs were worth and earned, won per CU; and each node's price, cheap hours and temperature limit. |
| `pumasi score [--days N] [-o json]` | Each node's score (0 to 1000: uptime, checks and honeypots, runs finished and lost), trust level and the disk the cluster timed (1.20); with `--days`, each node's score over that many days (1.23). |
| `pumasi honeypot list [--output json]` / `add <JOB> [--task N]` / `send <NODE> [--gpu] [--executor wasm\|docker\|microvm]` / `remove <ID>` / `release <ACCOUNT>` / `set [--on\|--off] [--new P] [--provider P] [--trusted P] [--struck P] [--image I] [--hold 24h] [--retime 24h]` | Honeypot tasks (1.20): the policy (chances in thousandths per trust level), the account's honeypots copied from finished jobs and their latest runs; `release` lets earnings held after a failed honeypot go after their usual hold. |
| `pumasi node set <NODE> [--slots N\|--default-slots] [--max-cpu-percent P\|--all-cpus] [--hours 22:00-07:00\|--any-time] [--idle-minutes M\|--no-idle] [--only-on-ac\|--any-power] [--electricity-price WON] [--cheap-hours 23-07@WON] [--max-temperature C]` | Change when a node takes tasks: its agent (a 1.7 service) writes them to `agent.toml` and restarts with them once idle. Without options, shows them. The dashboard's node page and `PUT /api/v1/nodes/NODE/settings` do the same. The electricity price, cheap hours and temperature limit (1.22, `off` removes one) are kept by the control plane, with no restart (`PUT /api/v1/nodes/NODE/energy`). |
| `pumasi node wake <NODE>` | Send the Wake-on-LAN magic packet of an offline node that runs with `--wake-on-lan`, from the machines of the cluster on its LAN. The dashboard's Wake button and `POST /api/v1/nodes/NODE/wake` do the same. |
| `pumasi node rename <NODE> <NAME>` / `--reset` | Give a node a display name (status, dashboard, events, the `name` label, any NODE argument); it replaces the agent's `--name` until `--reset`. The dashboard's node page and `POST /api/v1/nodes/NODE/rename` do the same. |
| `pumasi bench [--quick] [--json] [--dir DIR] [--estimate [--price WON] [--watts W]]` | Benchmark this machine the way the agent does and print the profile; `--estimate` (1.22) adds the CU per hour it would earn at full load (the cluster's rates when a ticket is at hand) and, with a price, what its power would cost per hour and per CU. |
| `pumasi job <ID> [--output] [--out DIR]` | Per-task state, node, attempts, time, cost and check result, and (1.21) each attempt's end and what it used, retries, suspension and hints for tasks that asked for far more than they used; stdout/stderr with `--output`; downloads output files with `--out`. |
| `pumasi job rerun <ID> --failed\|--task N...` / `job suspend <ID>` / `job resume <ID>` | Run a job's failed (or the named) tasks again under the same id; hold a job (queued tasks wait, running ones go back to the queue, from a checkpoint where it keeps them) and let it go on (1.21). The dashboard's job page and `POST /api/v1/jobs/ID/rerun\|suspend\|resume` do the same. |
| `pumasi cu list \| add <ACCOUNT> <CU> \| payout <ACCOUNT> <CU> \| ledger [--account A]` | Balances in CU (available, held, spent, earned), grants, payouts, and the ledger (`pumasi credit` still works). |
| `pumasi prices [set --memory-gib-hour X --storage-gib-month X --storage-hdd-gib-month X --storage-nvme-gib-month X --default-quota SIZE --egress-gib X --gpu-tflops-hour X --gpu-vram-gib-hour X --ledger prepaid\|mutual --credit-limit CU --hold 1h --verify-rate 10% --max-strikes 3]` | Show or change the CU rates, the ledger mode and the settlement policy. |
| `pumasi receipts <ID> [--export FILE]` | A job's signed usage receipts, with the GPU part of each price. |
| `pumasi verify-receipts FILE [--cluster ID]` | Check exported receipts offline. |
| `pumasi cancel <ID>` | Cancel queued and running tasks of a job. |
| `pumasi remove-node <NODE>` | Revoke a node (by name or id prefix). It needs a new ticket to come back. |
| `pumasi login <TICKET> [--sso \| --ldap USER]` | Manage a remote cluster from this machine, with the admin ticket or an access ticket; `--sso` (device flow) and `--ldap` sign in with a sign-in ticket from `pumasi sso ticket`. |
| `pumasi sso status` / `sso oidc --issuer URL --client-id ID --client-secret-file F` / `sso ldap --url ldaps://... --user-base DN` / `sso map RULE ROLE` / `sso unmap RULE` / `sso session 12h` / `sso device on\|off` / `sso ticket` | Single sign-on: an OpenID Connect provider or an LDAP directory, rules (`group:`, `email:`, `domain:`, `anyone`) giving `admin`, `viewer` or `submitter:ACCOUNT`, how long a sign-in lasts, whether `pumasi login --sso` (device flow, off by default) is allowed, and the ticket people sign in with. `--off` turns a method off. `sso scim token LABEL` / `scim status` / `scim revoke ID`: SCIM provisioning tokens for the identity provider (1.12). |
| `pumasi audit ls [--after N] [--limit N] [--json] [-f]` / `audit verify [--json] [--against HEAD [--pruned FILE]]` / `audit export [--syslog udp://\|tcp://HOST:PORT] [--state F] [-f]` / `audit prune --before 365d\|--through N [--save FILE\|--no-save] [--yes]` | The audit log: entries, a check of the whole hash chain with a head signed by the cluster key, syslog (RFC 5424) export, and pruning old entries behind a checkpoint the cluster key signs (1.12). |
| `pumasi admin rotate` | Replace the admin secret: every copy of the old admin ticket stops working. |
| `pumasi confidential ls [--json]` / `confidential trust ID [--note N]` / `confidential untrust ID` | TEE nodes and the launch measurements their guests attested with; keys go only to guests whose measurement is trusted. |
| `pumasi trust \| untrust <NODE>` | Let a provider's node run `tier = "trusted"` jobs, or stop it (your own machines always do). |
| `pumasi cordon \| uncordon \| drain <NODE>` | Stop new tasks going to a node, take it back, or also move its running tasks elsewhere. |
| `pumasi label <NODE> k=v... \| k-` / `taint <NODE> key[=value]... \| key-` | Node labels for job selectors; taints keep away jobs that do not tolerate them. |
| `pumasi quota [ACCOUNT --slots N --gpus N --cu-per-day CU --max-priority N --storage SIZE --images P,.. --require-digest yes --executors E,.. --network deny --selector S --tolerations T,.. --max-timeout D --max-gpus-per-task N --max-job-cpus N --max-job-memory SIZE --max-job-cu CU] [--clear]` | Show every account's limits, job policy and usage, or change one (`none` or `any` lifts a limit). `--add-images`, `--remove-images` (and the same for `executors` and `tolerations`) change one entry of a list. |
| `pumasi access create NAME --role admin\|submitter\|viewer [--account A] [--ttl 30d]` / `ls` / `revoke ID\|NAME` | Tickets with a role for other people; `pumasi whoami` shows the one in use, with a submitter's quota and job policy. `pumasi access sessions [--revoke ID]` lists the dashboard's signed-in browsers. |
| `pumasi schedule add NAME job.toml --cron "0 3 * * *" [--account A] [--overlap]` / `ls` / `rm NAME` / `run NAME` | Jobs submitted on a cron schedule. |
| `pumasi apply -f cluster.toml [--dry-run] [--prune]` | Make labels, taints, cordons, quotas, schedules, alert rules, per-node thresholds, silences and webhooks match a file; applying twice changes nothing. |
| `pumasi get nodes\|jobs\|accounts\|schedules\|access [-l SELECTOR] [-o json]` / `describe node\|job\|account\|schedule NAME` | List things, or show one in detail. |
| `pumasi top [--interval 2s] [--once]` | Every node's CPU, memory, disk, network, temperature and GPUs, the queue and firing alerts, refreshed until Ctrl-C. |
| `pumasi metrics [NODE] [--since 1h] [-o json]` | The latest metrics of every node, or one node's history. |
| `pumasi logs <JOB> [-t TASK] [-f]` | A task's stdout and stderr; `-f` follows it while it runs. |
| `pumasi events [-f] [--since 1h] [-n 50] [-o json]` | Cluster events: nodes, jobs, checks, preemptions, alerts. |
| `pumasi alert ls` / `alert set [--node-offline 1m] [--failure-rate 50%] [--disk 90%] [--temperature 90] [--perf-drop 25%] [--smart on] [--check-mismatch on] [--repeat 4h] [--resolved on] [--on NODE\|SELECTOR] [--defaults]` | Alert rules and what fires now; `off` turns a rule off, `--on` sets offline, disk and temperature thresholds for some nodes (`inherit` drops them). |
| `pumasi alert silence [RULE] [--on NODE\|SELECTOR] [--for 2h] [--comment TEXT]` / `alert unsilence ID` | Keep alerts quiet for a while, or stop doing so. |
| `pumasi net [-o json]` | Round trip and bandwidth between nodes, as last measured. |
| `pumasi webhook add NAME URL [--format slack\|discord\|telegram\|ntfy\|email\|webpush\|json]` / `ls` / `rm NAME` / `test NAME` | Where alerts go (Telegram, ntfy and email from 1.22; phone push, `webpush`, from 1.23, added from the dashboard). |
| `pumasi ha status [-o json]` / `ha invite [--ttl 1h]` / `ha remove ID` | Control plane replicas: who leads and how far each has the log, a ticket for one more replica, take one out. |
| `pumasi cluster replica <TICKET> [--net public\|local] [--bind ADDR]` | Run this machine as a control plane replica (restart it later with `pumasi cluster start`). |
| `pumasi backup FILE` / `pumasi cluster restore FILE` | A consistent copy of the control plane's state and cluster key, and a control plane made from one. |
| `pumasi ui [--listen ADDR] [--login-only] [--no-open] [--url-file F] [--max-upload 4GiB] [--api-only] [--tls-cert F --tls-key F \| --acme DOMAIN [--acme-email E] [--acme-challenge http-01]] [--real-ip-header H] [--trusted-proxy ADDR[/PREFIX]] [--public-url URL]` | The web dashboard and its JSON API, served from this machine (default 127.0.0.1:7400); `--api-only` for programs elsewhere (bearer tickets only), `--tls-cert` for HTTPS, `--acme` for HTTPS with a certificate from Let's Encrypt it renews itself (1.19), `--public-url` the address browsers use (SSO sends them back to it), `--trusted-proxy` a reverse proxy on another machine whose `--real-ip-header` is believed. |
| `pumasi exec module.wasm [--input DIR] [--seed S] [--gpu] [ARGS...]` | Run a module locally in the agent's sandbox (stdin is passed through, `DIR` appears at `/input`, `/output` is saved to `pumasi-out/exec`, `--seed` for deterministic mode, `--gpu` gives it this machine's best WebGPU adapter). |

`--home DIR` or `PUMASI_HOME` changes the state directory, which lets you run
a cluster and several agents on one machine for testing. `PUMASI_LOG=debug`
turns on verbose logs.

## Job file

A job runs on one of three executors with the same file format and commands:

| | `wasm` (default) | `docker` | `microvm` |
| --- | --- | --- | --- |
| Runs | a `wasm32-wasip1` module or a `wasm32-wasip2` component (1.16) | any Linux OCI image | any Linux OCI image |
| Where | every node | only nodes started with `--allow-docker` (providers also need an invite with `--allow-docker`) | nodes started with `--allow-microvm`, providers included |
| Isolation | Wasmtime sandbox, safe for untrusted code | container, only for machines and people you trust | a VM with its own kernel per task |
| Network | never | off by default, `network = true` to allow, a list (1.27, Docker engine only) only what it names | off by default, `network = true` reaches public addresses only, a list (1.18) only what it names |
| GPUs | `gpus = 1` (up to 8): any GPU through WebGPU (nodes with `--allow-webgpu`, experimental) | `gpus = N`, `gpus = 0.5` (part of one) or `gpu = {...}` (NVIDIA, AMD on Linux) | `gpus = N`, passed through with VFIO (Linux, experimental) |
| Files | `/input`, `/output` | `/input`, `/output` | `/input`, `/output` |

WASM job:

```toml
name = "estimate-pi"                  # optional, defaults to the module name
module = "montecarlo.wasm"            # a wasm32-wasip1 command module, or a wasm32-wasip2 component
shards = 16                           # N tasks; {shard} and {shards} are substituted
args = ["sample", "{shard}", "5000000"]
env = { MODE = "fast" }               # optional
stdin = "input.txt"                   # optional, fed to every task
files = ["data/", "lookup.csv"]       # optional, appear under /input; "store:NAME" mounts a dataset
max_attempts = 3                      # placements before giving up on lost nodes
# retries = 2                         # try a failed task again (1.21); it sees PUMASI_RETRY
# retry_on = ["exit", "oom", "timeout", "error"]  # the default; "exit:75" for one code
# retry_delay = "10s"                 # before the first retry, doubling up to 1h
deterministic = true                  # default (off with gpus): virtual clock + seeded random, so results can be checked
# gpus = 1                            # one GPU through WebGPU (the pumasi_webgpu imports)
# gpu = { features = ["shader-f16"] } # only adapters with these WebGPU features (shader-f16, subgroups, timestamp-query, float32-filterable, texture-compression-bc/-etc2/-astc)
priority = 0                          # -1000..1000; higher runs first and may preempt lower
after = []                            # job ids that must succeed before this job starts
tolerations = []                      # taints of nodes it may run on, e.g. ["gpu-only"]
# queue_timeout = "30m"               # fail (with each node's reason) if no node starts it by then

[selector]                            # only nodes whose labels match (see Cluster management)
os = "linux"

[resources]
memory_mb = 32                        # memory cap per task (default 256)
timeout = "2m"                        # wall-clock cap per task (default 5m)
fuel = 10_000_000_000                 # instruction budget per task (wasm only, default unlimited)
```

Docker job:

```toml
name = "wordcount"
image = "python:3.12-slim"            # setting `image` selects the docker executor
command = ["python", "/input/count.py", "{shard}", "{shards}"]
files = ["count.py", "texts/"]        # copied into /input of every task
shards = 4
network = false                       # default; true allows outbound network; microVMs also take
                                      # a list ["pypi.org:443", "*.example.com"] or
                                      # { allow = [...], mbps = 20 } (1.18)
# gpus = 1                            # GPUs per task ("all": every GPU of the node)
# gpus = 0.5                          # part of one GPU, shared with other tasks (0.01 to 0.99)
# gpu = { vendor = "nvidia", min_vram_gb = 16 }  # which GPUs (vendor: nvidia, amd, any)
# gpu = { vendor = "nvidia", capabilities = ["graphics"] }  # drawing (EGL, OpenGL, Vulkan) or "video" (NVENC)

# checkpoint = true                   # move with what it saved in /checkpoint (1.9)
# checkpoint_every = "15m"            # and ask it for a checkpoint on this period (1.21)

[resources]
memory_mb = 512
cpus = 1.5                            # CPU cap per task (docker only)
timeout = "10m"
```

MicroVM job (the same image and command, in a VM):

```toml
name = "wordcount-vm"
executor = "microvm"                  # required: `image` alone means docker
image = "python:3.12-slim"
command = ["python", "/input/count.py", "{shard}", "{shards}"]
files = ["count.py", "texts/"]
shards = 4

[resources]
memory_mb = 256                       # the VM gets this plus ~96 MiB for its kernel
cpus = 1                              # rounded up to whole vCPUs
timeout = "2m"                        # covers boot and run, not the first image pull
```

Any job may set `tier = "trusted"` (only your machines and providers you
trust run it) and a microVM job `tier = "confidential"` (see
[Confidential jobs](#confidential-jobs-hidden-even-from-the-machines-owner)).

Paths in `files` are relative to the job file; directories are copied
recursively and keep their relative path under `/input`. Larger inputs go
through the [file store](#the-cluster-file-store), as do outputs over
32 MiB. Whatever a task writes to `/output` is downloaded by `pumasi run`
into `pumasi-out/<job id>/task-<N>/`. stdout and stderr are captured up to
4 MiB each.

Containers run with `--network none` unless `network = true`, with memory,
CPU and process caps, `no-new-privileges`, and no host directories mounted
(files are copied in and out). The one exception: on Windows, NVIDIA tasks
that ask for `graphics` get Docker Desktop's `/usr/lib/wsl` read-only, the
GPU driver's Linux libraries, which Docker Desktop leaves out of GPU
containers (`--docker-wsl-libs no` on the agent turns it off). Images are pulled on first use; images from
a registry with a login in `pumasi secret` come through the file store.

A microVM task runs the image's entrypoint and command (or the job's
`command`) as the image's user, with `/input` as the working directory,
like `docker run`. Its root filesystem is the image, read-only and shared by
all tasks, under a fresh writable layer that is thrown away afterwards. Each
task boots in well under a second with KVM.

Instead of `shards`, list tasks explicitly:

```toml
module = "convert.wasm"

[[task]]
args = ["a.png"]
stdin = "a.png"

[[task]]
args = ["b.png"]
stdin = "b.png"
```

Any language that targets `wasm32-wasip1` works for WASM jobs (Rust, C/C++,
Zig, Go, TinyGo, ...), and since 1.16 so do WASI preview 2 components
(`wasm32-wasip2`, or anything that exports `wasi:cli/run`), with the same
sandbox, limits and deterministic mode; `examples/montecarlo/montecarlo-component.wasm`
is the sample built that way. Components have no GPU yet: the WebGPU
imports are for core modules until Wasmtime runs `wasi:webgpu`. A per-task `files = [...]` in a `[[task]]` adds files
only that task sees.

In deterministic mode (the default for WASM jobs) the clocks start at
2000-01-01 and advance 1 ms per read, and random numbers come from a seed
derived from the job and task index. A task that needs real time or fresh
randomness sets `deterministic = false`; its provider runs are then never
checked.

## How it works

```
             admin ticket                     join ticket
  pumasi CLI ───────────────►  control plane  ◄─────────── pumasi agent (laptop)
                               (scheduler,    ◄─────────── pumasi agent (desktop)
                                redb state)   ◄─────────── pumasi agent (Pi)
                  all links: iroh QUIC, dialed by public key, NAT traversal + relay fallback
```

- **Control plane** (`crates/cluster`): membership, join tokens, a task
  queue ordered by priority (first in, first out within one) and a
  scheduler that places tasks on the node with the most free slots among
  those that offer the job's executor, enough memory and GPUs, match its
  selector and tolerations and are not cordoned, within the account's
  quota, preempting lower-priority tasks when nothing has room. State
  (members, jobs, task results and output files, modules and input bundles)
  is persisted in redb, so a restart resumes queued and interrupted work.
- **Agent** (`crates/agent`): connects out to the control plane, so it works
  from behind NAT. It runs WASM tasks in Wasmtime (memory, fuel and
  wall-clock caps, only `/input` and `/output` visible) and, when allowed,
  docker tasks through the Docker CLI and microvm tasks in Firecracker or
  QEMU VMs whose init is `pumasi-guest` (`crates/guest`). It reports stdout, stderr, output
  files, exit status, fuel used and wall time. Modules and shared input files
  are sent to each node once per job, not once per task.
- **Protocol** (`crates/proto`): postcard frames over iroh QUIC streams.
  Every node is identified by its ed25519 key; nobody can impersonate it.
- **Failure handling**: an agent that disconnects or misses heartbeats loses
  its tasks to other nodes (up to `max_attempts`). Agents reconnect with
  backoff. Task-level failures (trap, non-zero exit, out of fuel or memory,
  timeout) are reported, not retried.
- **Receipts and settlement**: the agent signs each run's usage with its
  node key; the control plane checks it against the result it received,
  caps the wall time at what it observed itself, prices it in CU at the
  node's billed CPU score, countersigns it and stores it next to the ledger
  entries it caused, in one transaction.
- **Benchmarks**: agents send a performance profile signed with their node
  key; the control plane times providers' CPU benchmark itself with a
  seeded challenge before trusting a score above the reference.
- **Devices**: agents also send a signed device profile (GPUs with their
  benchmark and what can use them, and whether microVMs can have a
  network). The scheduler hands out GPUs one by one, like slots, and
  providers' GPUs are timed with a challenge before they are billed above
  the reference.

## Security model

- Join tickets are bearer secrets with an expiry and optional use count.
  Once a node joins, its public key is remembered; the ticket is not needed
  again. `remove-node` revokes it.
- The admin ticket in `~/.pumasi/cluster/admin.ticket` grants full control.
  Treat it like a password. Give other people access tickets instead
  (`pumasi access create`): `submitter` tickets work with one account's
  jobs, schedules and datasets and see only those, `viewer` tickets only
  read. Every request is checked against the ticket's role on the control
  plane; revoked and expired tickets stop working at once.
- `pumasi ui --api-only` on the internet (through a tunnel, a proxy or
  `--tls-cert`) takes bearer tickets only and rate limits wrong ones per
  client address; refuses plain HTTP on other addresses than loopback;
  and gives each client only what its ticket's role and its account's job
  policy allow. A submitter ticket that leaks can still run whatever that
  account's policy allows (on Docker nodes, containers that share the
  host kernel), so keep policies narrow (pinned images, no network) and
  revoke tickets with `pumasi access revoke`.
- SSO sign-ins become access tickets with the role their rules give and
  the session length (`pumasi sso session`); `pumasi access revoke NAME`
  signs a person out everywhere. OIDC uses the code flow with PKCE, state
  and nonce and checks ID tokens against the provider's keys; LDAP binds
  over LDAPS or StartTLS. `pumasi admin rotate` retires a leaked admin
  ticket.
- Every change, refusal, sign-in and node join is in a hash-chained audit
  log (`pumasi audit verify` checks it and signs its head); export it to
  syslog to keep a copy out of the cluster's reach. The full threat model,
  including the API exposed to the internet, is in
  [docs/threat-model.md](docs/threat-model.md); report vulnerabilities as
  [SECURITY.md](SECURITY.md) says.
- WASM tasks are sandboxed from the machine running them (only their own
  `/input` and `/output`, no network, memory and CPU caps).
- Docker tasks are only as isolated as a container: they share the host
  kernel. That is why an agent runs them only after its owner passes
  `--allow-docker`. Use it on your own machines and in clusters of people
  you trust.
- MicroVM tasks protect the provider's machine from the job: each task gets
  its own kernel behind KVM (Firecracker, which also confines itself with
  seccomp), only its own disks, and memory and vCPU caps. It has no network
  device unless the job sets `network = true`, and then only a card whose
  traffic the agent forwards to public addresses (never the provider's own
  machine or network). A passed-through GPU is behind the IOMMU, and only
  GPUs whose whole IOMMU group can go with them are passed through.
  Image layers are unpacked inside a VM, never on the host. The provider
  still sees everything the task does (open tier) unless the job is
  confidential.
- Provider machines (other people's, admitted with `pumasi invite`) get WASM
  and microVM tasks, Docker only if the invite allowed it, and never settle a
  check: only your own machines are trusted to arbitrate. MicroVM results are
  not deterministic, so they are not spot-checked.
- A provider can return made-up results; signatures prove who claimed what,
  not that it is true. Checks catch it statistically: with the default 10%
  rate, a provider faking 20 results is caught with 88% probability, loses
  every held earning that a check rejects, and is suspended after 3 strikes.
  Earnings are held for an hour so a later check can still claw them back.
- Open and trusted tasks are **not** hidden from the machine's owner: do
  not send secrets to machines you do not trust (`tier = "trusted"` keeps a
  job on your own machines and providers you trust). Confidential tasks
  are: their image, inputs and outputs reach the node only sealed, and the
  keys go only to a SEV-SNP or TDX guest whose signed report the control
  plane checked against AMD's or Intel's certificates, for that very run,
  with a launch measurement the admin trusts (`pumasi confidential
  trust`). The node can still see that a task ran, how long, how much it
  read and wrote, and its memory size; it can stop it or return no
  result, but not read or change it. The control plane holds the keys, so
  it, its replicas and backups, and whoever holds the admin ticket can read
  confidential jobs: run the control plane on a machine you trust.
  `--insecure-test-tee` (tests only) turns all of this into a show.
- Agent upgrades are signed by the control plane's key, which agents learned
  when they joined, and checked against the signed SHA-256 before they run.
  Whoever holds the admin ticket can roll out a binary to your machines (and
  to providers that opted in), so the admin ticket is as sensitive as root
  on them. Release binaries come with `SHA256SUMS`, and with GitHub build
  provenance attestations once the repository is public
  (`gh attestation verify pumasi-linux-x86_64 -R syang0531/pumasi`).

## Roadmap

Phases 1 to 17 are what an organization needs to run Pumasi on its own
machines and use it from anywhere. The internal security review of the
scope in [docs/security-review.md](docs/security-review.md) is done
(findings and fixes in the [threat model](docs/threat-model.md#internal-review-for-10));
1.0 was tagged after a green run of the long checks (5-hour soaks on
Linux and macOS, 20 minutes per fuzz target) on the tagged commit
([release notes](docs/releases/v1.0.0.md); 1.0.1 fixes GPU drawing in Docker on
Windows and the Blender example: [notes](docs/releases/v1.0.1.md); 1.1.0 adds your own relay servers and clearer ticket errors: [notes](docs/releases/v1.1.0.md); 1.2.0 installs the control plane and the dashboard as services, lists and revokes join tickets, and fixes microVMs on macOS: [notes](docs/releases/v1.2.0.md); 1.2.1 explains Smart App Control blocks on Windows: [notes](docs/releases/v1.2.1.md); 1.2.2 keeps rollouts from downgrading: [notes](docs/releases/v1.2.2.md); 1.2.3 serves the dashboard behind a tunnel: [notes](docs/releases/v1.2.3.md); 1.3.0 renames nodes, upgrades the cluster to the newest release from the dashboard, API or CLI, and gives vz microVMs on macOS 11+ (old Intel Macs on Big Sur too) a network: [notes](docs/releases/v1.3.0.md). 1.3.2 makes microVMs boot on Intel Macs: [notes](docs/releases/v1.3.2.md). 1.4.0 changes a service's options without reinstalling it, edits account policies from the dashboard and the API, lets a submitter check a job before sending it, and splits each task's time into waiting, fetching, pulling, running and storing: [notes](docs/releases/v1.4.0.md). 1.4.1 fixes a control plane that froze when a node could not start a task, and Windows services that `Restart-Service` could not restart: [notes](docs/releases/v1.4.1.md). 1.5.0 handles machines that sleep (stay awake while working, say goodbye, Wake-on-LAN) and adds `executor = "image"`: [notes](docs/releases/v1.5.0.md). 1.5.1 adds `--trusted-proxy`, so a reverse proxy on another machine no longer makes every client share one failed sign-in limit: [notes](docs/releases/v1.5.1.md). 1.6.0 streams microVM output while tasks run, reports every GPU and Windows temperatures, measures the network between nodes and adds alert silences, repeat notices and per-node thresholds: [notes](docs/releases/v1.6.0.md). 1.7.0 keeps dashboard sign-ins across restarts, edits alert rules, webhooks, prices, schedules, `cluster.toml` and each node's availability in the browser, and adds canary rollouts, streaming charts and a phone layout: [notes](docs/releases/v1.7.0.md). 1.8.0 keeps the file store on several machines and adds an S3 gateway: [notes](docs/releases/v1.8.0.md). 1.9.0 adds gang scheduling, spreading and affinity, CPU and memory quotas, checkpoints and schedule time zones: [notes](docs/releases/v1.9.0.md). 1.10.0 stops runaway WebGPU shaders at the job's timeout, times WebGPU adapters and AMD GPUs with the GPU check, and lets tasks share a GPU (`gpus = 0.5`, MIG slices): [notes](docs/releases/v1.10.0.md). 1.11.0 runs Docker on Windows without Docker Desktop, from boot (`pumasi docker setup`), and microVMs on Windows on Arm: [notes](docs/releases/v1.11.0.md). 1.12.0 adds SCIM provisioning, audit log pruning behind a signed checkpoint, limits shared by every dashboard, the CLI behind an HTTPS proxy and followers answering the dashboard's reads: [notes](docs/releases/v1.12.0.md). 1.13.0 upgrades the control plane itself after the agents, replicas one at a time, with a rollback when the new binary does not come back healthy, and fixes the three checks that failed now and then in CI: [notes](docs/releases/v1.13.0.md). 1.14.0 keeps microVMs warm for the next task of an image, lets microVM tasks checkpoint, and reads Mac temperatures and GPU power from the SMC and IOReport: [notes](docs/releases/v1.14.0.md). 1.15.0 puts per-node alert thresholds and silences in `cluster.toml`, edits schedules and secrets in the browser, pushes the dashboard's charts, streams microVM output past 1 MiB, reads Intel and AMD GPU temperatures, measures the network to the file store and shows events in Korean: [notes](docs/releases/v1.15.0.md). 1.16.0 gives parts of NVIDIA GPUs a memory limit with MPS, benchmarks MIG slices, draws over WebGPU with textures and render passes, gives wasm tasks several GPUs and runs WASI preview 2 components: [notes](docs/releases/v1.16.0.md). 1.17.0 removes the WSL Docker in one go and repairs it when changed by hand, and reads Windows CPU temperatures from Open Hardware Monitor and HWiNFO: [notes](docs/releases/v1.17.0.md). 1.18.0 gives microVM jobs UDP, IPv6, allow lists, bandwidth caps and billed egress, Firecracker a network without QEMU, pulls private images once into the store, and adds node cache quotas: [notes](docs/releases/v1.18.0.md). 1.19.0 reads from followers for the API and the CLI, keeps sign-in limits across a failover, lets a replica that moved rejoin by itself, pushes `?wait=` and `logs -f`, caps CPUs, memory and CU per job, and gets the dashboard's certificate with ACME: [notes](docs/releases/v1.19.0.md). 1.20.0 slips honeypot tasks with known answers into providers' queues, times their disk and memory and all their figures again every day, and gives each provider a score that placement prefers: [notes](docs/releases/v1.20.0.md). 1.21.0 retries failed tasks, reruns a job's failed tasks, suspends and resumes jobs, saves checkpoints on a period, shows what each run really used and takes allow lists in schedules: [notes](docs/releases/v1.21.0.md). 1.22.0 measures each run's energy, sets each node's electricity price against what it earns, pauses nodes over a temperature, estimates a machine's earnings before it joins, lets Linux agents read CPU power without root and sends alerts to Telegram, ntfy and email: [notes](docs/releases/v1.22.0.md). 1.23.0 brings honeypots, held earnings and score history into the dashboard, retries to its submit form, job files, `url_env` and prune to its `cluster.toml` editor and your own binaries to its Upgrade panel, and installs it as a phone app that gets alerts as push notices: [notes](docs/releases/v1.23.0.md). 1.24.0 starts network tasks on warm microVMs, restores first tasks from Firecracker snapshots, gives idle guests' memory back, passes pings through the gateway and reads fan speeds, with an alert for a fan that stops while the machine is hot: [notes](docs/releases/v1.24.0.md). 1.25.0 follows GPU tasks with GPU honeypots (WGSL over WebGPU, CUDA in Docker), shows each run's GPU time and memory, cordons a GPU that keeps throwing hardware errors and opens more WebGPU features: [notes](docs/releases/v1.25.0.md). 1.26.0 mounts the file store as a folder over WebDAV, keeps dataset versions by a retention policy, shares datasets between accounts, caps each dataset's share of node caches and lets the admin size the image cache: [notes](docs/releases/v1.26.0.md). 1.27.0 gives Docker jobs allow lists, caps and billed egress (also in the WSL distro on Windows), runs the Windows agent at sign-in without administrator, rotates service logs and writes the Windows Event Log: [notes](docs/releases/v1.27.0.md); 1.28.0 hands control plane leadership over before a leader restarts, upgrades across an agent protocol change with the control plane first, signs releases, keeps saved tickets following the replicas, moves to jiff, lets SCIM give access and gets wildcard certificates over ACME DNS-01: [notes](docs/releases/v1.28.0.md)). There has been no
paid third-party audit yet ([SECURITY.md](SECURITY.md)). Phases 20 to 28
fill in what is still missing for GPUs, Windows, old Macs, the file store,
cluster management, the dashboard and monitoring. Phase 20 (1.4) closed
the open issues from real use, phase 21 (1.5) handles machines that sleep
phase 22 (1.6) fills in monitoring, phase 23 (1.7) the dashboard, phase 24 (1.8) the file store, phase 25 (1.9) scheduling, phase 26 (1.10) GPUs, phase 27 (1.11) Windows, phase 28 (1.12) operations, phase 29 (1.13) upgrades that reach the control plane, phase 30 (1.14) old Intel Macs, phase 31 (1.15) what monitoring and the dashboard had left, phase 32 (1.16) GPUs, phase 33 (1.17) Windows, phase 34 (1.18) the file store and microVM networks, phase 35 (1.19) high availability and the remote API, phase 36 (1.20) result checks for work that is not deterministic and phase 37 (1.21) retries, reruns and periodic checkpoints phase 38 (1.22) energy and electricity against earnings phase 39 (1.23) the dashboard's CLI-only leftovers and push alerts phase 40 (1.24) faster microVMs for old Macs and fans phase 41 (1.25) GPU honeypots, GPU use per run and GPU health, phase 42 (1.26) the store as a folder, retention and sharing phase 43 (1.27) Docker allow lists, a Windows agent without administrator and service logs, and phase 44 (1.28) leadership transfer, signed releases and upgrades across protocols. Phase 45 (1.29) is planned: what outside providers need; each phase's scope and gate are in [docs/roadmap.md](docs/roadmap.md).
Phases 18 and 19 are only for trading with other clusters and are on hold.

| Phase | Scope | Status |
| --- | --- | --- |
| 1 | Private cluster: agent, control plane, iroh networking, WASM and Docker executors, file input/output, CLI | done |
| 2 | Invited outside providers (open tier), usage receipts signed by node and cluster, fixed price list, prepaid credit ledger, sampled re-runs to check results | done |
| 3 | microVM executor: same OCI images as docker jobs in Firecracker or QEMU VMs, behind the same job format, open to providers | done |
| 4 | Distribution and install: release binaries for six platforms with SHA256SUMS, install scripts, OS services, signed cluster-driven upgrades with rollback | done |
| 5 | Windows: Docker Desktop (WSL 2), microVMs with QEMU + WHPX (TCG fallback), pinned QEMU install, Job Objects, built-in ext4 formatter and guest init | done |
| 6 | Old Intel Macs (macOS 10.15+), Virtualization.framework microVMs, availability policy (on AC power, idle, hours, CPU cap, memory-aware slots) | done |
| 7 | Benchmarks and compute units (CU): signed node performance profiles (CPU, memory bandwidth, disk class and speed with fio, SMART wear, latency), 1 CU = one reference vCPU for one hour with per-resource CU rates, ledger in integer milli-CU, group-local ledger for money-free pooling | done |
| 8 | Cluster file store (iroh-blobs): versioned datasets, `store:` mounts and output datasets, inputs and outputs of any size, resumable hash-checked transfers, node caches shared between nodes, reference GC, quotas, storage and egress billed in CU, private registry images | done |
| 9 | GPUs and microVM devices: NVIDIA (NVML, CUDA benchmark) and AMD detection, signed device profiles, GPU time billed in CU, per-GPU scheduling, Docker GPU jobs, GPU checks for providers, VFIO passthrough (experimental), filtered microVM networking | done |
| 10 | Cluster management: node labels and taints, job selectors and tolerations, cordon and drain, priorities with preemption, per-account quotas (slots, GPUs, CU per day, priority, storage), role tickets (admin, submitter, viewer), declarative `apply` with `get` and `describe`, cron schedules, job dependencies | done |
| 11 | Monitoring and alerts: node metrics (CPU, memory, disk, network, temperature, GPUs) kept 7 days with downsampling, `top`, live `logs -f`, `events`, opt-in Prometheus endpoint with a Grafana dashboard, alert rules (node offline, failure rate, disk, temperature, benchmark drop, SMART, check mismatch) sent to Slack, Discord or JSON webhooks | done |
| 12 | Web dashboard built into the binary (`pumasi ui`): overview, nodes with charts, cordon and drain, jobs with submit, live output, cancel and output downloads, storage with uploads and downloads, CU and ledger, invites and access tickets, prices, events and alerts; sign-in with access tickets and their roles, Korean and English, JSON API with OpenAPI, Playwright tests in CI | done |
| 13 | Control plane high availability: state replicated over Raft (openraft) to 3 or 5 control planes, automatic failover with nodes, CLI and dashboard following the leader, tickets listing every replica, replicas catching up from snapshots, `pumasi backup` and `cluster restore` | done |
| 14 | WebGPU executor (experimental): wasm jobs with `gpus = 1` run WGSL compute shaders on any GPU through wgpu (Vulkan, Metal, DX12, GL) and the `pumasi_webgpu` imports, signed adapter profiles with a WGSL benchmark, adapters sharing slots with listed GPUs, GPU time billed in CU, matrix multiplication and blur examples checked against the CPU on Linux, Windows and macOS in CI, glibc Linux binaries that can load GPU drivers | done |
| 15 | Remote API clients: per-account job policies (images and digests, executors, no network, forced selector, tolerations, longest timeout, GPUs per task), who submitted each job and the image digests it ran, `queue_timeout`, the nodes that can take an account's work now (and why the others cannot), Docker re-checked by running agents, `pumasi ui --api-only` with HTTPS (`--tls-cert`) and failed sign-in limits, a Cloudflare Tunnel guide, `?wait=` long polling, curl examples run in CI, GPU driver capabilities for drawing (`gpu.graphics`, `gpu check --docker-run`) and a Blender example | done |
| 16 | Confidentiality tiers: `trusted` (owner machines and trusted providers) and `confidential` (SEV-SNP and TDX microVMs): images and inputs sealed on the control plane, remote attestation checked against AMD's and Intel's certificates (recorded reports and forgeries tested in CI), keys released only to a fresh guest with an admin-trusted launch measurement, sealed results, `pumasi confidential` and the dashboard's measurement list | done |
| 17 | Self-hosting 1.0: SSO (OIDC and LDAP, groups mapped to role tickets), tamper-evident audit log (hash chain, JSON and syslog export), threat model (including the API and tunnel exposed to the internet: leaked tickets, policy bypasses, request floods), cargo-audit, cargo-deny, CodeQL and fuzzing in CI, an SSO end-to-end test against Keycloak and OpenLDAP, an internal security review, operations guide, long soak tests on Linux and macOS, then the 1.0 tag. Also: job retention (`--keep-jobs`), admin secret rotation, per-ticket request limits | done (1.0) |
| 20 | Issues from real use: agent options changed and shown without reinstalling the service (`service set`), account quotas and job policies from the dashboard and a documented API with add/remove, submitters reading their own policy and `?validate=1`, per-task pull, run and upload times, node names in task views | done (1.4) |
| 21 | Machines that sleep and machines without Docker: stay awake while running tasks, report sleep so tasks move at once, Wake-on-LAN for queued work, `executor = "image"` (Docker where there is Docker, a microVM elsewhere), idle detection under a Windows service, `--on-pause requeue`, a guide for Linux on 2013-2014 Macs | done (1.5) |
| 22 | Monitoring: live microVM output, Windows temperatures, GPU metrics for Intel, AMD and Apple, the last hour kept across restarts, node-to-node latency and bandwidth, alert silences and per-label thresholds | done (1.6) |
| 23 | Dashboard: sessions that survive restarts, editing alerts, webhooks, prices, schedules, labels and node availability in the browser, canary rollouts, streaming charts, phone layout | done (1.7) |
| 24 | File store on several machines: replicas on owner nodes labelled for storage with repair and scrubbing, writes acknowledged on enough copies, release binaries on every control plane, an S3-compatible gateway in `pumasi ui` | done (1.8) |
| 25 | Scheduling: gangs, spreading, affinity and anti-affinity, CPU and memory quotas, per-label quotas, checkpoints kept across preemption, drain, pauses and sleep (Docker and WASM), schedule time zones | done (1.9) |
| 26 | GPUs: WebGPU shaders stopped at the job's timeout (worker process), the GPU challenge over WebGPU, `shader-f16` and subgroups, AMD and other CUDA-less GPUs benchmarked and checked over WebGPU, ROCm Docker jobs, parts of GPUs (`gpus = 0.5`), MIG slices as GPUs | done (1.10) |
| 27 | Windows: Docker in a Pumasi-managed WSL distro (`pumasi docker setup`: no Docker Desktop, no sign-in, NVIDIA GPUs), ARM64 microVMs (QEMU 11, WHPX or TCG); no HCS backend (a script measures it on real PCs) | done (1.11) |
| 28 | Operations: shared and per-peer request limits, audit log pruning behind a signed checkpoint, SCIM, the CLI behind an HTTPS proxy, follower reads | done (1.12) |
| 29 | Upgrades that reach the control plane (replicas one at a time, with rollback) and the dashboard service; the Intel Mac, Windows and HA restart failures in CI; soaks on Windows | done (1.13) |
| 30 | Old Intel Macs: warm microVMs and reused image disks, microVM checkpoints, SMC and Apple Silicon sensors, building for Intel Macs after GitHub's Intel runner | done (1.14) |
| 31 | Monitoring and the dashboard: per-node thresholds and silences in `cluster.toml`, schedules and secrets in the browser, pushed charts, live microVM output past 1 MiB, Intel and AMD GPU temperatures, the network to the store, Korean events | done (1.15) |
| 32 | GPUs: memory limits for parts of NVIDIA GPUs (MPS), benchmarked MIG slices, WebGPU textures and render passes, several adapters per task, WASI preview 2 components | done (1.16) |
| 33 | Windows: a one-step `docker remove` and a `docker setup` that repairs, CPU temperatures from Open Hardware Monitor and HWiNFO; HCS and signing wait for real-PC numbers and SignPath | done (1.17) |
| 34 | File store and microVM networks: node cache quotas, private images through the store, UDP, IPv6, per-job allow lists, bandwidth caps, billed egress, Firecracker networks on TAP devices | done (1.18) |
| 35 | High availability and the remote API: the API and CLI reading from followers, limits replicated across failovers, replicas that move, pushed `?wait=`, per-job CPU, memory and CU caps, ACME | done (1.19) |
| 36 | Result checks: honeypot tasks with known answers, disk and memory challenges, periodic re-benchmarks, a score per provider | done (1.20) |
| 37 | Cluster management: retries on failure, reruns of failed tasks, suspended jobs, periodic checkpoints, each task's CPU, memory, disk and network use, schedules with allow lists | done (1.21) |
| 38 | Monitoring: energy per task, electricity cost against CU earned (and an estimate before joining), pausing above a temperature, CPU power without root on Linux, Telegram, ntfy and email alerts, longer history | done (1.22) |
| 39 | Dashboard: honeypots, holds and score history in the browser, retries, reruns and suspend, `cluster.toml` job files and prune, your own binaries for canaries, Web Push alerts on the phone | done (1.23) |
| 40 | MicroVMs and old Intel Macs: warm guests for network tasks, snapshots for first tasks, memory given back by a balloon, ICMP, fan speeds and a stopped-fan alert | done (1.24) |
| 41 | GPUs: built-in GPU honeypots, GPU time and memory per task, Xid, ECC and throttling events with GPUs cordoned on repeated errors, more WebGPU features | done (1.25) |
| 42 | File store: datasets mounted as folders over WebDAV, retention by versions and age, sharing between accounts, cache quotas per dataset | done (1.26) |
| 43 | Windows and Docker networks: allow lists, caps and billed egress for Docker (root Linux agents and the WSL distro), a Windows agent without administrator, rotated service logs; HCS and signing when real-PC numbers and SignPath arrive | done (1.27) |
| 44 | Operations and supply chain: openraft 0.10 leadership transfer, upgrades across protocol changes, signed releases with expiry and key rotation, tickets that follow the cluster, jiff, SCIM creating accounts, ACME DNS-01 | done (1.28) |
| 45 | Providers: honeypots without a pattern and with more images, deposits held from earnings, the confidential tier's scratch disk, network, TCB minimum and leases | planned (1.29) |
| 18 | Hub, called Madang (마당, "the yard"; separate private repository `madang`): provider discovery, latency probes, trust scores, cross-group CU ledger with a hub fee | on hold |
| 19 | Buying CU with won through the hub (Toss Payments); no cash-out, no transfers between users | on hold |

Known gaps: agents older than the release that added control plane
replicas follow only the replica they joined. WebGPU is experimental: it is
checked on software rasterizers in CI and on real GPUs by hand, and
components cannot use it (core modules only, until Wasmtime runs
`wasi:webgpu`). Parts of GPUs share memory on trust except under MPS
(Linux, NVIDIA Volta or newer, an agent as root), which limits programs
that do not unset it; only MIG slices are a hard boundary. Accounts
exist only inside one cluster (SSO signs people in and SCIM takes access
away, and since 1.28 its groups count at sign-in and it makes personal accounts, but there is no SAML), and CU are not connected to real payments. GPUs are checked on real hardware by hand, not in CI (hosted
runners have none); VFIO passthrough is experimental and NVIDIA-only
(Turing and newer, with the open kernel modules); Intel and Apple GPUs are
used only through WebGPU. MicroVM networks need QEMU, Virtualization.framework or a root
agent for Firecracker, and forward only ICMP echo of ICMP (IPv4 only from Windows hosts); Docker jobs take allow lists and caps
only with the Docker engine (not Docker Desktop, Podman or rootless Docker). MicroVMs need KVM (Linux), Virtualization.framework
(macOS 11+) or WHPX (Windows) for speed (QEMU without them works but
is slow; Windows on ARM falls back to emulation where QEMU's WHPX does not work). WHPX and
Virtualization.framework guests are checked on real machines only: CI
runners have WHPX only nested, where it breaks QEMU's disks and the agent
falls back to emulation, and hosted Mac runners cannot virtualize at all.
macOS 10.15 and 11 themselves have no CI runners either. The Intel Mac
binary is built on Apple Silicon and its tests also run there under
Rosetta 2 (1.14), which goes on after GitHub retires its last Intel runner
(announced until autumn 2027); from then on the SMC readings, Intel GPUs
and Virtualization.framework on Intel are checked on real Intel Macs only.
Live microVM output goes up to the 4 MiB of each stream that the result
keeps (through the output disk under Firecracker and QEMU; under vz, a
console slower than the task leaves the rest to the result).
Windows reports a GPU's temperature but not its power, Linux reports CPU
package power only to an agent running as root, and Windows desktops
without a hardware monitor (LibreHardwareMonitor, Open Hardware Monitor or
HWiNFO) often have no temperature to report (few boards fill in the ACPI
thermal zones). The dashboard's `cluster.toml` editor shows the silences
a `cluster.toml` made from 1.17 on; older ones appear once the file is
applied again, and silences made on the Events page or with `alert
silence` stay off it (the Events page lists them all).
Replicas from before 1.13 are upgraded by hand once, and a rollout across
an agent protocol change (1.28) needs the control plane's own binary in
it. Release signatures (1.28) start with the first release after the
owner sets the release key, and `install.ps1` checks them only with an
installed pumasi. The remote API has
no built-in tunnel (Cloudflare Tunnel or a reverse proxy does that), and
its own certificates (ACME) take wildcards only over DNS-01 through
Cloudflare or RFC 2136 (1.28); limits shared between dashboards are written down every 2
seconds, so a leader that crashes can lose the last 2 seconds of counts;
and uploads through Cloudflare stop at its plan's body limit. Drawing in Docker is checked on real
GPUs by hand; EEVEE on a Linux host runs under Xvfb and so on the CPU
unless the image brings its own GPU display (Cycles is not affected). Confidential VMs are checked in CI with a
test stand-in for the TEE (an ordinary microVM that cannot attest for
real) and against recorded SEV-SNP reports and TDX quotes; real SEV-SNP
and TDX servers are checked by hand, since hosted runners and cloud
confidential VMs cannot start them. Confidential tasks cannot use GPUs
(NVIDIA's confidential computing mode needs H100-class GPUs and is not
supported yet) or a network, run on x86-64 only, keep everything in the
VM's memory (no encrypted scratch disk yet), and are run again if the
control plane restarts or fails over while they run. The SEV-SNP check
does not yet enforce a minimum firmware (TCB) version beyond what AMD
still certifies, and TDX measurements cover MRTD, RTMR1 and RTMR2 (the
firmware's own RTMR0 is not pinned). Honeypots catch a provider that
answers wrongly often, not one that cheats on a few tasks only; built-in
Docker and microVM honeypots use one image (`pumasi honeypot set
--image`), built-in GPU ones exist for WebGPU and for Docker on NVIDIA
only (not for AMD under Docker or GPUs passed to microVMs), and account honeypots cannot use the
file store. The disk challenge proves the work, not where the data sat:
an agent modified to keep it in memory passes it. Periodic checkpoints
are Docker's and WASM's (not microVMs'), gangs cannot have retries, and
off Linux Docker usage is sampled every 2 seconds, so short peaks can be
missed.

## Development

```sh
cargo test --workspace     # unit tests + end-to-end tests over real iroh connections
cargo clippy --workspace --all-targets -- -D warnings
```

`scripts/ci/service-upgrade.sh OLD NEW WORKDIR` (CI runs it on Linux,
macOS and Windows) installs the `OLD` binary as a real service with a join
ticket, restarts the service, rolls `NEW` out with `pumasi upgrade rollout
--wait` and checks that the node runs it; `--foreground` does the same
without a service manager. Build two different binaries with
`PUMASI_BUILD_ID`: `PUMASI_BUILD_ID=new cargo build -p pumasi-cli`.

The end-to-end tests in `crates/cluster/tests/e2e.rs` start a control plane
and agents on localhost and cover sharded jobs, node failure and rescheduling,
ticket rejection and reuse, reconnect without a ticket, cancellation, fuel
limits, bad admin credentials, restarting the control plane, docker jobs
with input/output files (skipped when no Linux Docker daemon is available),
an invited provider paid in CU with verifiable receipts, a dishonest
provider caught by check runs, refunded and suspended, signed benchmark
profiles and a provider with an inflated CPU score caught by the
cluster's timing, mutual-mode lending and borrowing that adds up to zero, microVM
jobs on an invited provider, and an agent upgrade rollout (opt-in, forged
signature and tampered binary refused). `crates/cluster/tests/manage.rs`
covers selectors, drain and preemption, quotas, access tickets, `apply`
twice, dependent jobs across a control plane restart, and account job
policies, queue timeouts and capacity. The microVM test runs when `PUMASI_TEST_VM_DIR`
points at a directory prepared with `pumasi vm setup` (CI does this on Linux
with KVM, for Firecracker and for QEMU, and on Windows with QEMU in software
emulation, using a binary built with the guest init embedded through
`PUMASI_EMBED_GUEST=<absolute path>`):

```sh
cargo build --release -p pumasi-guest --target x86_64-unknown-linux-musl
cargo run -p pumasi-cli -- vm setup --vm-dir /tmp/vm --guest target/x86_64-unknown-linux-musl/release/pumasi-guest
PUMASI_TEST_VM_DIR=/tmp/vm cargo test -p pumasi-cluster --test e2e microvm
```

The dashboard's browser tests (`crates/dashboard/e2e`, Playwright) start a
control plane, two agents and `pumasi ui` from the debug build, then sign
in, submit a job, follow its output, download its outputs, drain the node
running a task, try a viewer ticket, upload and download a dataset, and
call the JSON API:

```sh
cargo build -p pumasi-cli
cd crates/dashboard/e2e && npm ci && npx playwright install chromium && npx playwright test
```

`scripts/ci/api-doc.sh` runs every `sh` example of
[docs/api.md](docs/api.md), in order, against a control plane, an agent
and `pumasi ui --api-only` from the debug build (CI runs it in the
dashboard job; it needs `curl`, `jq` and `unzip`). `crates/dashboard/tests/ui.rs`
covers `--api-only` over TLS, the failed sign-in limit and `?wait=`.

## Code signing policy

Windows release binaries are being set up for signing (see
[docs/signing.md](docs/signing.md)): free code signing provided by
[SignPath.io](https://about.signpath.io), certificate by
[SignPath Foundation](https://signpath.org). Signed binaries are built only
by this repository's release workflow on GitHub-hosted runners, from the
tagged source, and each signing request is approved by hand.

- Committers and reviewers: [syang0531](https://github.com/syang0531)
- Approvers: [syang0531](https://github.com/syang0531)

Privacy: Pumasi has no telemetry. This program will not transfer any
information to other networked systems unless specifically requested by the
user or the person installing or operating it. What the operator sets up
does talk to other systems: the cluster's own machines; relay servers that
connect machines on other networks (by default n0's public iroh relays,
which see only encrypted traffic; `--relay` picks your own); container
registries for the images jobs name; GitHub, the Firecracker project and
the QEMU for Windows builds when `pumasi vm setup` or the install scripts
download; AMD and Intel attestation services for confidential jobs; and
webhooks and identity providers the cluster's configuration names.

## Contributing

Reports from real use are the most useful contribution: what machines you
joined, what you ran, and where it went wrong or felt awkward. Open an
[issue](https://github.com/syang0531/pumasi/issues/new/choose);
[CONTRIBUTING.md](CONTRIBUTING.md) covers pull requests, and
[SECURITY.md](SECURITY.md) how to report a vulnerability privately.

## Sponsor

Pumasi is free and Apache-2.0. If it is useful to you, you can support
its development through [GitHub Sponsors](https://github.com/sponsors/syang0531).

## License

Apache-2.0.
