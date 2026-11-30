//! Result checks for work that re-running cannot check (1.20): honeypot
//! tasks with known answers, disk and memory challenges next to the CPU
//! one, and a score per provider.
//!
//! - **Honeypots.** The control plane slips tasks whose answer it already
//!   knows into providers' queues: built-in ones it makes up per executor
//!   ([`builtin_wasm`], [`builtin_shell`]) and copies of an account's own
//!   finished jobs (`pumasi honeypot add`). A wrong answer is treated like
//!   a failed check, and the provider's earnings stay held.
//! - **Disk and memory challenges.** Like the CPU challenge of
//!   [`crate::perf`], the control plane sends a seed, times the answer and
//!   recomputes it. The agent measures its own profile with the same code
//!   ([`disk_chunk`], [`block_fold`], [`memory_pass`]), so an honest
//!   claim and the cluster's timing agree.
//! - **Scores.** Uptime, check and honeypot results and completed runs
//!   make one number per node ([`score`]) that placement prefers.

use serde::{Deserialize, Serialize};

use crate::{
    job::{Executor, JobId},
    perf::DiskClass,
};

/// Disk challenges read in blocks of this size (4 KiB, as random reads
/// in the benchmark).
pub const DISK_BLOCK: usize = 4096;
/// And write and read sequentially in chunks of this size.
pub const DISK_CHUNK: usize = 1 << 20;
/// Blocks per chunk.
pub const BLOCKS_PER_CHUNK: usize = DISK_CHUNK / DISK_BLOCK;

// ---------------------------------------------------------------------------
// Policy and views
// ---------------------------------------------------------------------------

/// How a node's results are trusted, which sets how often it gets a
/// honeypot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustLevel {
    /// One of the owner's machines: never gets a honeypot.
    Owner,
    /// A provider's machine an admin trusts (`pumasi trust`).
    Trusted,
    /// A provider that has passed fewer than [`NEW_UNTIL`] checks and
    /// honeypots.
    New,
    Provider,
    /// A provider with a strike (a failed check or honeypot, a forged
    /// receipt, a wrong benchmark answer).
    Struck,
}

/// Passed checks and honeypots before a provider is no longer new.
pub const NEW_UNTIL: u32 = 10;

impl std::fmt::Display for TrustLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrustLevel::Owner => "owner",
            TrustLevel::Trusted => "trusted",
            TrustLevel::New => "new",
            TrustLevel::Provider => "provider",
            TrustLevel::Struck => "struck",
        })
    }
}

/// The cluster's honeypot and challenge settings (`pumasi honeypot set`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyPolicy {
    /// Honeypots are sent at all.
    pub honeypots: bool,
    /// Chance, in thousandths, that a provider gets a honeypot after each
    /// task it finishes, by trust level.
    pub new_permille: u32,
    pub provider_permille: u32,
    pub trusted_permille: u32,
    pub struck_permille: u32,
    /// The image of built-in Docker and microVM honeypots: any image with
    /// a POSIX `sh`. An image the cluster's real jobs use hides them best.
    /// Empty: no built-in image honeypots.
    pub image: String,
    /// A provider that fails a honeypot has none of its earnings released
    /// for this long.
    pub hold_secs: u64,
    /// The cluster times providers' CPU, disk and memory again this often
    /// (0: only when their profile changes).
    pub retime_secs: u64,
}

impl Default for VerifyPolicy {
    fn default() -> Self {
        Self {
            honeypots: true,
            new_permille: 100,
            provider_permille: 20,
            trusted_permille: 0,
            struck_permille: 250,
            image: "busybox:1.36".into(),
            hold_secs: 24 * 3600,
            retime_secs: 24 * 3600,
        }
    }
}

impl VerifyPolicy {
    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, v) in [
            ("new", self.new_permille),
            ("provider", self.provider_permille),
            ("trusted", self.trusted_permille),
            ("struck", self.struck_permille),
        ] {
            anyhow::ensure!(
                v <= 1000,
                "the {name} honeypot rate is above 1000 per mille"
            );
        }
        anyhow::ensure!(
            !self.image.starts_with('-') && !self.image.contains(char::is_whitespace),
            "invalid image name"
        );
        anyhow::ensure!(
            self.retime_secs == 0 || self.retime_secs >= 600,
            "time providers again every 10 minutes at most"
        );
        Ok(())
    }

    /// The chance, in thousandths, that a node of this level gets a
    /// honeypot after a task.
    pub fn permille(&self, level: TrustLevel) -> u32 {
        if !self.honeypots {
            return 0;
        }
        match level {
            TrustLevel::Owner => 0,
            TrustLevel::Trusted => self.trusted_permille,
            TrustLevel::New => self.new_permille,
            TrustLevel::Provider => self.provider_permille,
            TrustLevel::Struck => self.struck_permille,
        }
    }
}

/// Changes to the policy; `None` leaves a field alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyPolicyPatch {
    pub honeypots: Option<bool>,
    pub new_permille: Option<u32>,
    pub provider_permille: Option<u32>,
    pub trusted_permille: Option<u32>,
    pub struck_permille: Option<u32>,
    pub image: Option<String>,
    pub hold_secs: Option<u64>,
    pub retime_secs: Option<u64>,
}

impl VerifyPolicyPatch {
    pub fn apply(&self, p: &mut VerifyPolicy) {
        if let Some(v) = self.honeypots {
            p.honeypots = v;
        }
        if let Some(v) = self.new_permille {
            p.new_permille = v;
        }
        if let Some(v) = self.provider_permille {
            p.provider_permille = v;
        }
        if let Some(v) = self.trusted_permille {
            p.trusted_permille = v;
        }
        if let Some(v) = self.struck_permille {
            p.struck_permille = v;
        }
        if let Some(v) = &self.image {
            p.image = v.trim().to_string();
        }
        if let Some(v) = self.hold_secs {
            p.hold_secs = v;
        }
        if let Some(v) = self.retime_secs {
            p.retime_secs = v;
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A honeypot copied from one of an account's finished tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoneypotView {
    pub id: u32,
    pub account: String,
    /// The job's name, which its copies carry too.
    pub name: String,
    pub executor: Executor,
    /// The job and task it was copied from.
    pub source: JobId,
    pub task: u32,
    /// A trusted node ran it again and got the same answer, so it does not
    /// change from run to run: only confirmed honeypots are sent.
    pub confirmed: bool,
    /// Why it is not used (its answer changed on a trusted node).
    pub problem: Option<String>,
    pub sent: u32,
    pub passed: u32,
    pub failed: u32,
    pub added_unix: u64,
}

/// How a honeypot run ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HoneypotResult {
    Passed,
    /// The answer was wrong.
    Failed,
    /// Nothing comparable came back (timeout, agent error, the node left):
    /// no one is blamed.
    Inconclusive(String),
}

impl std::fmt::Display for HoneypotResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HoneypotResult::Passed => f.write_str("passed"),
            HoneypotResult::Failed => f.write_str("FAILED"),
            HoneypotResult::Inconclusive(why) => write!(f, "inconclusive: {why}"),
        }
    }
}

/// One honeypot sent to a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoneypotRunView {
    pub job: JobId,
    pub node: String,
    pub node_name: String,
    /// `None` for a built-in one.
    pub honeypot: Option<u32>,
    pub executor: Executor,
    pub sent_unix: u64,
    /// `None` while it runs.
    pub result: Option<HoneypotResult>,
}

/// The cluster's timing of a node's disk, beside what its profile claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskCheck {
    pub claimed_class: DiskClass,
    pub claimed_seq_read_mb_s: u32,
    pub claimed_p50_us: u32,
    /// The best the cluster timed for this claim.
    pub seq_write_mb_s: u32,
    pub seq_read_mb_s: u32,
    /// Mean time of a 4 KiB random read, one at a time.
    pub read_us: u32,
    /// The class the timing says, which the `disk` label follows.
    pub class: DiskClass,
    /// Every answer was right (or late).
    pub correct: bool,
    pub attempts: u32,
    pub unix: u64,
}

/// The cluster's timing of a node's memory bandwidth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCheck {
    pub claimed_mb_s: u32,
    /// The best the cluster timed for this claim.
    pub measured_mb_s: u32,
    pub correct: bool,
    pub attempts: u32,
    pub unix: u64,
}

/// A node's score and what went into it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderScore {
    pub node: String,
    pub name: String,
    pub account: String,
    /// 0 to 1000; placement prefers higher.
    pub score: u32,
    pub level: TrustLevel,
    /// Share of the time it was online (sleep it announced not counted),
    /// over about the last week, in thousandths.
    pub uptime_permille: u32,
    /// From passed and failed checks and honeypots.
    pub checks_permille: u32,
    /// From runs it finished and runs it lost (it vanished, sent a
    /// forged receipt or its agent failed).
    pub completion_permille: u32,
    pub checks_passed: u32,
    pub strikes: u32,
    pub honeypots_passed: u32,
    pub honeypots_failed: u32,
    pub runs_done: u64,
    pub runs_lost: u64,
    pub disk: Option<DiskCheck>,
    pub memory: Option<MemoryCheck>,
    /// The `disk` label: the profile's class on owner machines, and on
    /// providers the class the cluster timed (none until it has).
    pub disk_label: Option<DiskClass>,
    /// Its account's earnings are held until then after a failed
    /// honeypot.
    pub held_until: Option<u64>,
}

/// Everything `pumasi honeypot` and `pumasi score` show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyView {
    pub policy: VerifyPolicy,
    pub honeypots: Vec<HoneypotView>,
    /// The latest honeypot runs, newest first.
    pub runs: Vec<HoneypotRunView>,
    pub scores: Vec<ProviderScore>,
    /// Accounts whose earnings are held after a failed honeypot, and
    /// until when.
    pub held: Vec<(String, u64)>,
    /// The runs in `runs` that were GPU honeypots (1.25).
    #[serde(default, deserialize_with = "crate::wire::trailing")]
    pub gpu_runs: Vec<JobId>,
}

/// A node's score once an hour (1.23): `points` are (the hour's start in
/// unix seconds, the score then), oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreSeries {
    pub node: String,
    pub name: String,
    pub points: Vec<(u64, u16)>,
}

/// The longest score history kept and shown, in days.
pub const SCORE_HISTORY_DAYS: u32 = 400;

/// A node's score from what went into it. Owner and trusted machines get
/// full marks for checks; a suspended node scores 0.
pub fn score(
    uptime_permille: u32,
    level: TrustLevel,
    passed: u32,
    strikes: u32,
    done: u64,
    lost: u64,
    suspended: bool,
) -> (u32, u32, u32) {
    let checks = match level {
        TrustLevel::Owner | TrustLevel::Trusted => 1000,
        // A new provider starts at half and earns the rest; a strike
        // weighs four passes.
        _ => {
            let good = passed as u64 + 1;
            (good * 1000 / (good + 1 + 4 * strikes as u64)) as u32
        }
    };
    let completion = ((done + 1) * 1000 / (done + lost + 1)) as u32;
    let total = if suspended {
        0
    } else {
        (uptime_permille.min(1000) + 2 * checks + completion) / 4
    };
    (total, checks, completion)
}

// ---------------------------------------------------------------------------
// Challenges
// ---------------------------------------------------------------------------

/// One step of a disk challenge. The cluster times each step's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskStep {
    /// Write `bytes` of [`disk_chunk`] data with the page cache bypassed,
    /// synced, into the work directory.
    Prepare { bytes: u64 },
    /// Read the whole file, a chunk at a time, in [`chunk_order`].
    Sequential,
    /// [`random_walk`] over the file: `reads` 4 KiB reads, each at an
    /// offset the last one's data decides. Then remove the file.
    Random { reads: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskChallenge {
    pub nonce: u64,
    /// The data's seed (the same for every step of one challenge).
    pub seed: u64,
    pub step: DiskStep,
}

/// The most a disk challenge may ask an agent to write; agents refuse
/// more.
pub const MAX_DISK_CHALLENGE_BYTES: u64 = 4 << 30;
/// The most random reads one disk challenge step may ask for.
pub const MAX_DISK_CHALLENGE_READS: u32 = 1 << 20;
/// The most memory a memory challenge may ask an agent to touch.
pub const MAX_MEMORY_CHALLENGE_BYTES: u64 = 1 << 30;
/// The most passes a memory challenge may ask for.
pub const MAX_MEMORY_CHALLENGE_PASSES: u32 = 4096;

/// Run [`memory_kernel`] and send back its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryChallenge {
    pub nonce: u64,
    pub seed: u64,
    /// Both buffers together.
    pub bytes: u64,
    pub passes: u32,
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Fills `out` (one chunk) with the challenge data of chunk `index`.
pub fn disk_chunk(seed: u64, index: u64, out: &mut [u8]) {
    let key = blake3::derive_key("pumasi disk challenge v1", &seed.to_le_bytes());
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(&index.to_le_bytes());
    h.finalize_xof().fill(out);
}

/// A cheap digest of one 4 KiB block that needs every byte of it.
pub fn block_fold(block: &[u8]) -> u64 {
    let mut a = 0xCBF2_9CE4_8422_2325u64;
    for w in block.as_chunks::<8>().0 {
        a = (a ^ u64::from_le_bytes(*w)).wrapping_mul(0x0000_0100_0000_01B3);
    }
    a
}

/// The folds of every block of one chunk.
pub fn chunk_folds(chunk: &[u8]) -> Vec<u64> {
    chunk
        .as_chunks::<DISK_BLOCK>()
        .0
        .iter()
        .map(|b| block_fold(b))
        .collect()
}

/// Every block's fold of a challenge file of `bytes`: what the control
/// plane recomputes to check the answers.
pub fn disk_folds(seed: u64, bytes: u64) -> Vec<u64> {
    let chunks = bytes / DISK_CHUNK as u64;
    let mut buf = vec![0u8; DISK_CHUNK];
    let mut out = Vec::with_capacity(chunks as usize * BLOCKS_PER_CHUNK);
    for c in 0..chunks {
        disk_chunk(seed, c, &mut buf);
        out.extend(chunk_folds(&buf));
    }
    out
}

/// The answer to [`DiskStep::Prepare`]: proof the data was made, from the
/// fold of each chunk's last block.
pub fn prepare_answer(nonce: u64, last_folds: impl IntoIterator<Item = u64>) -> [u8; 32] {
    let key = blake3::derive_key("pumasi disk prepare v1", &nonce.to_le_bytes());
    let mut h = blake3::Hasher::new_keyed(&key);
    for f in last_folds {
        h.update(&f.to_le_bytes());
    }
    *h.finalize().as_bytes()
}

/// The fold of each chunk's last block, from every block's fold.
pub fn last_folds(folds: &[u64]) -> impl Iterator<Item = u64> + '_ {
    folds.chunks(BLOCKS_PER_CHUNK).map(|c| c[c.len() - 1])
}

/// The order [`DiskStep::Sequential`] reads the chunks in.
pub fn chunk_order(seed: u64, nonce: u64, chunks: u32) -> Vec<u32> {
    let mut v: Vec<u32> = (0..chunks).collect();
    let mut x = seed ^ nonce.rotate_left(32);
    for i in (1..v.len()).rev() {
        x = splitmix(x);
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
    v
}

/// The answer to [`DiskStep::Sequential`], from each chunk's block folds
/// in reading order.
pub struct SequentialAnswer(blake3::Hasher);

impl SequentialAnswer {
    pub fn new(nonce: u64) -> Self {
        let key = blake3::derive_key("pumasi disk sequential v1", &nonce.to_le_bytes());
        Self(blake3::Hasher::new_keyed(&key))
    }

    pub fn chunk(&mut self, folds: &[u64]) {
        for f in folds {
            self.0.update(&f.to_le_bytes());
        }
    }

    pub fn finish(self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

/// The answer to [`DiskStep::Random`]: `reads` blocks, each picked by the
/// last one's fold, so they cannot be read ahead or in parallel.
/// `fold_at` reads block `i` and folds it.
pub fn random_walk<E>(
    nonce: u64,
    reads: u32,
    blocks: u64,
    mut fold_at: impl FnMut(u64) -> Result<u64, E>,
) -> Result<[u8; 32], E> {
    let key = blake3::derive_key("pumasi disk random v1", &nonce.to_le_bytes());
    let mut h = blake3::Hasher::new_keyed(&key);
    let blocks = blocks.max(1);
    let mut i = splitmix(nonce) % blocks;
    for j in 0..reads as u64 {
        let f = fold_at(i)?;
        h.update(&f.to_le_bytes());
        i = splitmix(nonce ^ f ^ j) % blocks;
    }
    Ok(*h.finalize().as_bytes())
}

/// Random reads for a challenge of about `millis` at `read_us` a read.
pub fn disk_reads(read_us: u32, millis: u64) -> u32 {
    (millis * 1000 / read_us.max(20) as u64).clamp(32, 8192) as u32
}

/// One pass of the memory benchmark and challenge: every word of `dst`
/// from the same word of `src` and another `offset` words on. Bound by
/// memory bandwidth (three streams), not arithmetic.
pub fn memory_pass(src: &[u64], dst: &mut [u64], key: u64, offset: usize) {
    let n = src.len();
    let r = ((key >> 58) | 1) as u32;
    let offset = offset % n.max(1);
    let (head, tail) = dst.split_at_mut(n - offset);
    for ((d, s), o) in head.iter_mut().zip(&src[..n - offset]).zip(&src[offset..]) {
        *d = (s ^ key).rotate_left(r).wrapping_add(*o);
    }
    for ((d, s), o) in tail.iter_mut().zip(&src[n - offset..]).zip(&src[..offset]) {
        *d = (s ^ key).rotate_left(r).wrapping_add(*o);
    }
}

/// The two buffers of the memory kernel, filled for `seed`.
pub fn memory_buffers(seed: u64, bytes: u64) -> (Vec<u64>, Vec<u64>) {
    let n = (bytes / 16).max(1024) as usize;
    let a: Vec<u64> = (0..n as u64)
        .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seed)
        .collect();
    (a, vec![0u64; n])
}

/// The key and offset of pass `p`.
pub fn memory_step(seed: u64, p: u32, n: usize) -> (u64, usize) {
    let k = splitmix(seed ^ (p as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93));
    (k, (splitmix(k) % n.max(1) as u64) as usize)
}

/// A digest of the buffer a run ended with.
pub fn memory_digest(buf: &[u64]) -> u64 {
    buf.iter().enumerate().fold(0u64, |acc, (i, w)| {
        acc.wrapping_add(w.wrapping_mul(2 * i as u64 + 1))
    })
}

/// The memory challenge: `passes` of [`memory_pass`] over two buffers of
/// `bytes` together, then a digest of the last one.
pub fn memory_kernel(seed: u64, bytes: u64, passes: u32) -> u64 {
    let (mut a, mut b) = memory_buffers(seed, bytes);
    let n = a.len();
    for p in 0..passes {
        let (k, off) = memory_step(seed, p, n);
        if p % 2 == 0 {
            memory_pass(&a, &mut b, k, off);
        } else {
            memory_pass(&b, &mut a, k, off);
        }
    }
    memory_digest(if passes % 2 == 1 { &b } else { &a })
}

/// Bytes a [`memory_kernel`] run moves, counted like the benchmark's
/// figure: the fill, three streams a pass, and the digest's read, of one
/// buffer each.
pub fn memory_traffic(bytes: u64, passes: u32) -> u64 {
    let one = (bytes / 16).max(1024) * 8;
    one * (2 + 3 * passes as u64)
}

/// Passes for a challenge of about `millis` at `mb_s`.
pub fn memory_passes(mb_s: u32, bytes: u64, millis: u64) -> u32 {
    let one = (bytes / 16).max(1024) * 8;
    let total = mb_s as u64 * 1_000_000 * millis / 1000;
    (total / (3 * one).max(1)).clamp(1, 256) as u32
}

/// The class a disk times as, by the rules of [`crate::perf::classify_disk`]
/// (a random read's mean time standing for the median).
pub fn timed_class(seq_read_mb_s: u32, read_us: u32) -> DiskClass {
    crate::perf::classify_disk(true, seq_read_mb_s, read_us)
}

/// Orders classes from slow to fast; `Unknown` is none.
pub fn class_rank(c: DiskClass) -> Option<u8> {
    match c {
        DiskClass::Hdd => Some(0),
        DiskClass::Ssd => Some(1),
        DiskClass::Nvme => Some(2),
        DiskClass::Unknown => None,
    }
}

// ---------------------------------------------------------------------------
// Built-in honeypots
// ---------------------------------------------------------------------------

/// A built-in WASM honeypot: a WASI command (as WAT) and what it prints.
/// Its constants, loop count and data differ every time, so no two have
/// the same module hash or size.
#[derive(Debug, Clone)]
pub struct BuiltinWasm {
    pub wat: String,
    pub stdout: Vec<u8>,
}

/// A WASI command made from `seed` that folds a random data segment and
/// runs a seeded integer loop, then prints the result in hex.
pub fn builtin_wasm(seed: u64) -> BuiltinWasm {
    let mut s = seed;
    let mut next = || {
        s = splitmix(s);
        s
    };
    let a = next();
    let b = next();
    let c = next();
    let m = next() | 1;
    let r = next() % 63 + 1;
    let sh = next() % 63 + 1;
    let iters = 500_000 + next() % 7_500_000;
    let len = (256 + next() % 16_128) as usize / 8 * 8;
    let data: Vec<u8> = (0..len / 8).flat_map(|_| next().to_le_bytes()).collect();

    // The same computation natively.
    let mut x = a;
    let mut y = b;
    for w in data.as_chunks::<8>().0 {
        x = (x ^ u64::from_le_bytes(*w)).wrapping_mul(m);
    }
    for _ in 0..iters {
        x = x.wrapping_mul(m).wrapping_add(c);
        y = (y ^ x).rotate_left(r as u32).wrapping_add(x >> sh);
    }
    let stdout = format!("{:016x}\n", x ^ y).into_bytes();

    let escaped: String = data.iter().map(|b| format!("\\{b:02x}")).collect();
    let end = 1024 + len;
    let wat = format!(
        r#"(module
  (import "wasi_snapshot_preview1" "fd_write" (func $w (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "{escaped}")
  (func (export "_start")
    (local $x i64) (local $y i64) (local $i i64) (local $p i32) (local $d i32)
    (local.set $x (i64.const {a:#x}))
    (local.set $y (i64.const {b:#x}))
    (local.set $p (i32.const 1024))
    (block $fd (loop $fl
      (br_if $fd (i32.ge_u (local.get $p) (i32.const {end})))
      (local.set $x (i64.mul (i64.xor (local.get $x) (i64.load (local.get $p))) (i64.const {m:#x})))
      (local.set $p (i32.add (local.get $p) (i32.const 8)))
      (br $fl)))
    (block $done (loop $round
      (br_if $done (i64.ge_u (local.get $i) (i64.const {iters})))
      (local.set $x (i64.add (i64.mul (local.get $x) (i64.const {m:#x})) (i64.const {c:#x})))
      (local.set $y (i64.add (i64.rotl (i64.xor (local.get $y) (local.get $x)) (i64.const {r}))
                             (i64.shr_u (local.get $x) (i64.const {sh}))))
      (local.set $i (i64.add (local.get $i) (i64.const 1)))
      (br $round)))
    (local.set $x (i64.xor (local.get $x) (local.get $y)))
    (block $hd (loop $hl
      (br_if $hd (i32.ge_u (local.get $d) (i32.const 16)))
      (local.set $p (i32.wrap_i64 (i64.and
        (i64.shr_u (local.get $x)
          (i64.extend_i32_u (i32.sub (i32.const 60) (i32.shl (local.get $d) (i32.const 2)))))
        (i64.const 15))))
      (i32.store8 (i32.add (i32.const 256) (local.get $d))
        (i32.add (local.get $p)
          (select (i32.const 48) (i32.const 87) (i32.lt_u (local.get $p) (i32.const 10)))))
      (local.set $d (i32.add (local.get $d) (i32.const 1)))
      (br $hl)))
    (i32.store8 (i32.const 272) (i32.const 10))
    (i32.store (i32.const 0) (i32.const 256))
    (i32.store (i32.const 4) (i32.const 17))
    (drop (call $w (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))
"#
    );
    BuiltinWasm { wat, stdout }
}

/// A built-in image honeypot: a `sh -c` command for any image with a
/// POSIX shell, and what it prints.
pub fn builtin_shell(seed: u64) -> (Vec<String>, Vec<u8>) {
    const P: u64 = 2_147_483_647;
    let mut s = seed;
    let mut next = || {
        s = splitmix(s);
        s
    };
    let mut x = next() % P;
    let m = 2 + next() % 65_000;
    let c = next() % P;
    let n = 3_000 + next() % 27_000;
    let script = format!(
        "x={x}; i=0; while [ $i -lt {n} ]; do x=$(( (x * {m} + {c}) % {P} )); i=$((i + 1)); done; echo $x"
    );
    for _ in 0..n {
        x = (x * m + c) % P;
    }
    (
        vec!["sh".into(), "-c".into(), script],
        format!("{x}\n").into_bytes(),
    )
}

// ---------------------------------------------------------------------------
// Built-in GPU honeypots (1.25)
// ---------------------------------------------------------------------------

/// The image of built-in CUDA honeypots: Python on Debian, pinned by
/// digest. Any image with `python3` works, since the NVIDIA Container
/// Toolkit puts the driver's `libcuda.so.1` in every GPU container; the
/// honeypot drives it through `ctypes` with a PTX kernel, as the agent's
/// own GPU benchmark does.
pub const CUDA_HONEYPOT_IMAGE: &str =
    "python:3.12-slim@sha256:5b5fe805d367f8f5a359ded6ab2652b7f9a206453ee6ee789c0045ba6ec15016";

/// Threads per workgroup (WGSL) and block (CUDA) of GPU honeypots.
const GPU_GROUP: u32 = 64;

/// The constants of one GPU honeypot kernel, all from its seed. Each
/// thread `i` computes [`gpu_honeypot_value`]; the program folds the
/// values in order ([`gpu_honeypot_fold`]) and prints the fold in hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuHoneypot {
    pub a: u32,
    pub b: u32,
    pub c: u32,
    pub d: u32,
    pub m: u32,
    pub r1: u32,
    pub r2: u32,
    pub rounds: u32,
    /// Threads: a multiple of [`GPU_GROUP`].
    pub threads: u32,
    /// The fold's start and multiplier.
    pub start: u64,
    pub mul: u64,
}

impl GpuHoneypot {
    pub fn new(seed: u64) -> Self {
        let mut s = seed;
        let mut next = || {
            s = splitmix(s);
            s
        };
        Self {
            a: next() as u32,
            b: next() as u32,
            c: next() as u32,
            d: next() as u32,
            m: next() as u32 | 1,
            r1: (next() % 31 + 1) as u32,
            r2: (next() % 31 + 1) as u32,
            rounds: (64 + next() % 192) as u32,
            threads: (64 + (next() % 193) as u32) * GPU_GROUP,
            start: next(),
            mul: next() | 1,
        }
    }

    /// What the program prints.
    pub fn stdout(&self) -> Vec<u8> {
        let values = (0..self.threads).map(|i| gpu_honeypot_value(self, i));
        format!("{:016x}\n", gpu_honeypot_fold(self, values)).into_bytes()
    }
}

fn honeypot_mix(mut h: u32) -> u32 {
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    h
}

/// Thread `i`'s value: 32-bit multiplies, xors, shifts and rotates, the
/// operations of the GPU challenge, which every GPU and WebGPU adapter
/// computes exactly.
pub fn gpu_honeypot_value(k: &GpuHoneypot, i: u32) -> u32 {
    let mut a = k.a ^ i;
    let mut b = k.b ^ i.wrapping_mul(k.m);
    for r in 0..k.rounds {
        a = honeypot_mix(a ^ b.rotate_left(k.r1) ^ r.wrapping_mul(0x9e37_79b9) ^ k.c);
        b = honeypot_mix(b ^ a.rotate_left(k.r2) ^ k.d);
    }
    a ^ b
}

/// The threads' values folded in order into 64 bits.
pub fn gpu_honeypot_fold(k: &GpuHoneypot, values: impl IntoIterator<Item = u32>) -> u64 {
    values
        .into_iter()
        .fold(k.start, |x, v| (x ^ v as u64).wrapping_mul(k.mul))
}

/// The WGSL compute shader of a GPU honeypot: one storage buffer of
/// `threads` values at binding 0.
pub fn gpu_honeypot_wgsl(k: &GpuHoneypot) -> String {
    format!(
        "@group(0) @binding(0) var<storage, read_write> out: array<u32>;

fn mix(v: u32) -> u32 {{
    var h = v;
    h = h ^ (h >> 16u);
    h = h * 0x7feb352du;
    h = h ^ (h >> 15u);
    h = h * 0x846ca68bu;
    h = h ^ (h >> 16u);
    return h;
}}

fn rotl(v: u32, n: u32) -> u32 {{
    return (v << n) | (v >> (32u - n));
}}

@compute @workgroup_size({GPU_GROUP})
fn main(@builtin(global_invocation_id) id: vec3<u32>) {{
    let i = id.x;
    if (i >= arrayLength(&out)) {{
        return;
    }}
    var a = {a:#x}u ^ i;
    var b = {b:#x}u ^ (i * {m:#x}u);
    for (var r = 0u; r < {rounds}u; r = r + 1u) {{
        a = mix(a ^ rotl(b, {r1}u) ^ (r * 0x9e3779b9u) ^ {c:#x}u);
        b = mix(b ^ rotl(a, {r2}u) ^ {d:#x}u);
    }}
    out[i] = a ^ b;
}}
",
        a = k.a,
        b = k.b,
        c = k.c,
        d = k.d,
        m = k.m,
        r1 = k.r1,
        r2 = k.r2,
        rounds = k.rounds,
    )
}

/// A built-in WebGPU honeypot (1.25): a WASI command that runs
/// [`gpu_honeypot_wgsl`] through the `pumasi_webgpu` imports, folds what
/// it reads back and prints the fold. It exits 2 without a GPU and 3 when
/// a GPU call fails, printing the host's reason.
pub fn builtin_webgpu(seed: u64) -> BuiltinWasm {
    let k = GpuHoneypot::new(seed);
    let wgsl = gpu_honeypot_wgsl(&k);
    let escaped: String = wgsl
        .bytes()
        .map(|b| match b {
            b'"' | b'\\' => format!("\\{b:02x}"),
            0x20..=0x7e => (b as char).to_string(),
            _ => format!("\\{b:02x}"),
        })
        .collect();
    let len = wgsl.len();
    assert!(1024 + len < 60_000, "the shader fits below the data");
    let bytes = k.threads * 4;
    let groups = k.threads / GPU_GROUP;
    // Memory: 0..1024 scratch, the shader at 1024, `main` at 60000, the
    // host's error message at 61000, the values from 65536 (three pages
    // hold the most threads).
    let wat = format!(
        r#"(module
  (import "pumasi_webgpu" "adapter" (func $adapter (param i32 i32) (result i32)))
  (import "pumasi_webgpu" "shader" (func $shader (param i32 i32 i32 i32) (result i32)))
  (import "pumasi_webgpu" "buffer" (func $buffer (param i64) (result i32)))
  (import "pumasi_webgpu" "read" (func $read (param i32 i64 i32 i32) (result i32)))
  (import "pumasi_webgpu" "dispatch" (func $dispatch (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "pumasi_webgpu" "error" (func $error (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $w (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 3)
  (data (i32.const 1024) "{escaped}")
  (data (i32.const 60000) "main")
  (func $fail (param $code i32)
    (i32.store (i32.const 0) (i32.const 61000))
    (i32.store (i32.const 4) (call $error (i32.const 61000) (i32.const 4000)))
    (drop (call $w (i32.const 2) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $exit (local.get $code)))
  (func (export "_start")
    (local $sh i32) (local $b i32) (local $p i32) (local $x i64) (local $d i32)
    (if (i32.lt_s (call $adapter (i32.const 61000) (i32.const 4000)) (i32.const 0))
      (then (call $fail (i32.const 2))))
    (local.set $sh (call $shader (i32.const 1024) (i32.const {len}) (i32.const 60000) (i32.const 4)))
    (if (i32.lt_s (local.get $sh) (i32.const 0)) (then (call $fail (i32.const 3))))
    (local.set $b (call $buffer (i64.const {bytes})))
    (if (i32.lt_s (local.get $b) (i32.const 0)) (then (call $fail (i32.const 3))))
    (i32.store (i32.const 100) (local.get $b))
    (if (i32.lt_s (call $dispatch (local.get $sh) (i32.const 100) (i32.const 1) (i32.const {groups}) (i32.const 1) (i32.const 1)) (i32.const 0))
      (then (call $fail (i32.const 3))))
    (if (i32.lt_s (call $read (local.get $b) (i64.const 0) (i32.const 65536) (i32.const {bytes})) (i32.const 0))
      (then (call $fail (i32.const 3))))
    (local.set $x (i64.const {start:#x}))
    (local.set $p (i32.const 65536))
    (block $fd (loop $fl
      (br_if $fd (i32.ge_u (local.get $p) (i32.const {end})))
      (local.set $x (i64.mul (i64.xor (local.get $x) (i64.load32_u (local.get $p))) (i64.const {mul:#x})))
      (local.set $p (i32.add (local.get $p) (i32.const 4)))
      (br $fl)))
    (block $hd (loop $hl
      (br_if $hd (i32.ge_u (local.get $d) (i32.const 16)))
      (local.set $p (i32.wrap_i64 (i64.and
        (i64.shr_u (local.get $x)
          (i64.extend_i32_u (i32.sub (i32.const 60) (i32.shl (local.get $d) (i32.const 2)))))
        (i64.const 15))))
      (i32.store8 (i32.add (i32.const 256) (local.get $d))
        (i32.add (local.get $p)
          (select (i32.const 48) (i32.const 87) (i32.lt_u (local.get $p) (i32.const 10)))))
      (local.set $d (i32.add (local.get $d) (i32.const 1)))
      (br $hl)))
    (i32.store8 (i32.const 272) (i32.const 10))
    (i32.store (i32.const 0) (i32.const 256))
    (i32.store (i32.const 4) (i32.const 17))
    (drop (call $w (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))
"#,
        start = k.start,
        mul = k.mul,
        end = 65536 + bytes,
    );
    BuiltinWasm {
        wat,
        stdout: k.stdout(),
    }
}

/// One 32-bit operation of a GPU honeypot round, on named registers
/// (`a`, `b`, and `t` and `u` as temporaries).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Xor(&'static str, &'static str, &'static str),
    XorK(&'static str, &'static str, u32),
    Shr(&'static str, &'static str, u32),
    Shl(&'static str, &'static str, u32),
    Or(&'static str, &'static str, &'static str),
    MulK(&'static str, &'static str, u32),
}

fn mix_ops(ops: &mut Vec<Op>, h: &'static str) {
    ops.extend([
        Op::Shr("t", h, 16),
        Op::Xor(h, h, "t"),
        Op::MulK(h, h, 0x7feb_352d),
        Op::Shr("t", h, 15),
        Op::Xor(h, h, "t"),
        Op::MulK(h, h, 0x846c_a68b),
        Op::Shr("t", h, 16),
        Op::Xor(h, h, "t"),
    ]);
}

/// One round of [`gpu_honeypot_value`], with `t` holding
/// `r * 0x9e3779b9` on entry.
fn round_ops(k: &GpuHoneypot) -> Vec<Op> {
    let mut ops = vec![
        Op::Xor("a", "a", "t"),
        Op::Shl("u", "b", k.r1),
        Op::Shr("t", "b", 32 - k.r1),
        Op::Or("u", "u", "t"),
        Op::Xor("a", "a", "u"),
        Op::XorK("a", "a", k.c),
    ];
    mix_ops(&mut ops, "a");
    ops.extend([
        Op::Shl("u", "a", k.r2),
        Op::Shr("t", "a", 32 - k.r2),
        Op::Or("u", "u", "t"),
        Op::Xor("b", "b", "u"),
        Op::XorK("b", "b", k.d),
    ]);
    mix_ops(&mut ops, "b");
    ops
}

fn ptx_reg(name: &str) -> &'static str {
    match name {
        "a" => "%ha",
        "b" => "%hb",
        "t" => "%ht",
        _ => "%hu",
    }
}

/// The PTX of a GPU honeypot kernel: `pumasi_honeypot(out, n)` writes
/// thread `i`'s value to `out[i]` for `i < n`. Target `sm_50`, like the
/// agent's benchmark: the driver compiles it for the GPU it has.
pub fn gpu_honeypot_ptx(k: &GpuHoneypot) -> String {
    use std::fmt::Write as _;
    let mut p = String::from(".version 6.0\n.target sm_50\n.address_size 64\n\n");
    let _ = writeln!(
        p,
        ".visible .entry pumasi_honeypot(.param .u64 out_ptr, .param .u32 n)
{{
  .reg .pred %p<3>;
  .reg .b32 %ha, %hb, %ht, %hu, %hr;
  .reg .b32 %r<8>;
  .reg .b64 %rd<4>;
  ld.param.u64 %rd1, [out_ptr];
  ld.param.u32 %r1, [n];
  mov.u32 %r2, %ctaid.x;
  mov.u32 %r3, %ntid.x;
  mov.u32 %r4, %tid.x;
  mad.lo.u32 %r5, %r2, %r3, %r4;
  setp.ge.u32 %p1, %r5, %r1;
  @%p1 bra HONEYPOT_END;
  xor.b32 %ha, %r5, {a};
  mul.lo.u32 %hb, %r5, {m};
  xor.b32 %hb, %hb, {b};
  mov.u32 %hr, 0;
HONEYPOT_ROUND:
  mul.lo.u32 %ht, %hr, 2654435769;",
        a = k.a,
        b = k.b,
        m = k.m,
    );
    for op in round_ops(k) {
        let r = ptx_reg;
        let line = match op {
            Op::Xor(d, a, b) => format!("xor.b32 {}, {}, {};", r(d), r(a), r(b)),
            Op::XorK(d, a, c) => format!("xor.b32 {}, {}, {c};", r(d), r(a)),
            Op::Shr(d, a, c) => format!("shr.u32 {}, {}, {c};", r(d), r(a)),
            Op::Shl(d, a, c) => format!("shl.b32 {}, {}, {c};", r(d), r(a)),
            Op::Or(d, a, b) => format!("or.b32 {}, {}, {};", r(d), r(a), r(b)),
            Op::MulK(d, a, c) => format!("mul.lo.u32 {}, {}, {c};", r(d), r(a)),
        };
        let _ = writeln!(p, "  {line}");
    }
    let _ = writeln!(
        p,
        "  add.u32 %hr, %hr, 1;
  setp.lt.u32 %p2, %hr, {rounds};
  @%p2 bra HONEYPOT_ROUND;
  xor.b32 %ha, %ha, %hb;
  cvta.to.global.u64 %rd1, %rd1;
  mul.wide.u32 %rd2, %r5, 4;
  add.u64 %rd3, %rd1, %rd2;
  st.global.u32 [%rd3], %ha;
HONEYPOT_END:
  ret;
}}",
        rounds = k.rounds,
    );
    p
}

/// A built-in CUDA honeypot (1.25): a `python3 -c` command for
/// [`CUDA_HONEYPOT_IMAGE`] (or any image with Python) that loads the
/// driver's `libcuda.so.1`, runs [`gpu_honeypot_ptx`] on the container's
/// GPU and prints the fold of what it computed.
pub fn builtin_cuda(seed: u64) -> (Vec<String>, Vec<u8>) {
    let k = GpuHoneypot::new(seed);
    let ptx = gpu_honeypot_ptx(&k);
    let script = format!(
        r#"import ctypes as C, sys
P = r'''{ptx}'''
L = None
for n in ("libcuda.so.1", "libcuda.so", "/usr/lib/wsl/lib/libcuda.so.1", "/usr/lib/x86_64-linux-gnu/libcuda.so.1", "/usr/lib/aarch64-linux-gnu/libcuda.so.1"):
    try:
        L = C.CDLL(n)
        break
    except OSError:
        pass
if L is None:
    sys.exit("no CUDA driver in the container")
def k(r, what):
    if r:
        sys.exit("%s failed (CUDA error %d)" % (what, r))
N = {threads}
k(L.cuInit(0), "cuInit")
d = C.c_int()
k(L.cuDeviceGet(C.byref(d), 0), "cuDeviceGet")
x = C.c_void_p()
k(L.cuCtxCreate_v2(C.byref(x), 0, d), "cuCtxCreate")
m = C.c_void_p()
k(L.cuModuleLoadData(C.byref(m), C.c_char_p(P.encode())), "cuModuleLoadData")
f = C.c_void_p()
k(L.cuModuleGetFunction(C.byref(f), m, b"pumasi_honeypot"), "cuModuleGetFunction")
p = C.c_uint64()
k(L.cuMemAlloc_v2(C.byref(p), C.c_size_t(N * 4)), "cuMemAlloc")
n = C.c_uint32(N)
a = (C.c_void_p * 2)(C.addressof(p), C.addressof(n))
k(L.cuLaunchKernel(f, C.c_uint(N // {GPU_GROUP}), C.c_uint(1), C.c_uint(1), C.c_uint({GPU_GROUP}), C.c_uint(1), C.c_uint(1), C.c_uint(0), None, a, None), "cuLaunchKernel")
k(L.cuCtxSynchronize(), "cuCtxSynchronize")
o = (C.c_uint32 * N)()
k(L.cuMemcpyDtoH_v2(o, p, C.c_size_t(N * 4)), "cuMemcpyDtoH")
h = {start}
for v in o:
    h = ((h ^ v) * {mul}) & 0xFFFFFFFFFFFFFFFF
print("%016x" % h)
"#,
        threads = k.threads,
        start = k.start,
        mul = k.mul,
    );
    (vec!["python3".into(), "-c".into(), script], k.stdout())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_reward_history_and_punish_strikes() {
        // A new provider with nothing yet: half marks for checks.
        let (s, checks, done) = score(1000, TrustLevel::New, 0, 0, 0, 0, false);
        assert_eq!((checks, done), (500, 1000));
        assert_eq!(s, (1000 + 1000 + 1000) / 4);
        // Twenty passes, all runs done, always online.
        let (good, _, _) = score(1000, TrustLevel::Provider, 20, 0, 50, 0, false);
        // One strike among them.
        let (struck, c, _) = score(1000, TrustLevel::Struck, 20, 1, 50, 0, false);
        assert!(good > struck && c < 1000, "{good} {struck}");
        // Owner machines: full marks for checks.
        assert_eq!(score(500, TrustLevel::Owner, 0, 0, 9, 1, false).1, 1000);
        // Lost runs and downtime count; suspension is zero.
        let (flaky, _, comp) = score(400, TrustLevel::Provider, 20, 0, 5, 5, false);
        assert!(flaky < good && comp < 600);
        assert_eq!(score(1000, TrustLevel::Provider, 20, 0, 50, 0, true).0, 0);
    }

    #[test]
    fn policy_rates_by_level() {
        let mut p = VerifyPolicy::default();
        assert_eq!(p.permille(TrustLevel::Owner), 0);
        assert!(p.permille(TrustLevel::Struck) > p.permille(TrustLevel::New));
        assert!(p.permille(TrustLevel::New) > p.permille(TrustLevel::Provider));
        VerifyPolicyPatch {
            honeypots: Some(false),
            ..Default::default()
        }
        .apply(&mut p);
        assert_eq!(p.permille(TrustLevel::Struck), 0);
        p.new_permille = 1001;
        assert!(p.validate().is_err());
    }

    #[test]
    fn disk_answers_agree_from_data_and_folds() {
        let (seed, nonce): (u64, u64) = (rand::random(), rand::random());
        let bytes = 4 * DISK_CHUNK as u64;
        let folds = disk_folds(seed, bytes);
        assert_eq!(folds.len(), 4 * BLOCKS_PER_CHUNK);
        // The agent's way: chunks in order, folded as read.
        let mut chunk = vec![0u8; DISK_CHUNK];
        let mut seq = SequentialAnswer::new(nonce);
        for c in chunk_order(seed, nonce, 4) {
            disk_chunk(seed, c as u64, &mut chunk);
            seq.chunk(&chunk_folds(&chunk));
        }
        let mut want = SequentialAnswer::new(nonce);
        for c in chunk_order(seed, nonce, 4) {
            let c = c as usize;
            want.chunk(&folds[c * BLOCKS_PER_CHUNK..(c + 1) * BLOCKS_PER_CHUNK]);
        }
        assert_eq!(seq.finish(), want.finish());
        // A random walk over the data and over the folds.
        let read = |i: u64| -> Result<u64, ()> {
            let mut c = vec![0u8; DISK_CHUNK];
            disk_chunk(seed, i / BLOCKS_PER_CHUNK as u64, &mut c);
            let o = (i as usize % BLOCKS_PER_CHUNK) * DISK_BLOCK;
            Ok(block_fold(&c[o..o + DISK_BLOCK]))
        };
        let a = random_walk(nonce, 50, folds.len() as u64, read).unwrap();
        let b = random_walk(nonce, 50, folds.len() as u64, |i| {
            Ok::<_, ()>(folds[i as usize])
        })
        .unwrap();
        assert_eq!(a, b);
        assert_ne!(
            a,
            random_walk(nonce + 1, 50, folds.len() as u64, |i| {
                Ok::<_, ()>(folds[i as usize])
            })
            .unwrap()
        );
        assert_ne!(
            chunk_order(seed, nonce, 64),
            chunk_order(seed, nonce + 1, 64)
        );
    }

    #[test]
    fn memory_kernel_is_seeded() {
        let a = memory_kernel(1, 1 << 16, 3);
        assert_eq!(a, memory_kernel(1, 1 << 16, 3));
        assert_ne!(a, memory_kernel(2, 1 << 16, 3));
        assert_ne!(a, memory_kernel(1, 1 << 16, 4));
        assert!(memory_passes(10_000, 64 << 20, 400) >= 1);
        assert_eq!(memory_traffic(1 << 20, 1), (1 << 16) * 8 * 5);
    }

    /// Runs a GPU honeypot's PTX for thread `tid` the way the GPU does:
    /// a small interpreter for the instructions it uses, so the text
    /// itself (not only what it was made from) computes the value.
    fn run_ptx(ptx: &str, tid: u32, n: u32) -> Option<u32> {
        use std::collections::HashMap;
        let body: Vec<&str> = ptx
            .lines()
            .map(str::trim)
            .skip_while(|l| !l.starts_with("ld.param.u64"))
            .take_while(|l| *l != "}")
            .collect();
        let labels: HashMap<&str, usize> = body
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.strip_suffix(':').map(|n| (n, i)))
            .collect();
        let mut regs: HashMap<String, u64> = HashMap::new();
        let mut preds: HashMap<String, bool> = HashMap::new();
        regs.insert("%ctaid.x".into(), (tid / 64) as u64);
        regs.insert("%ntid.x".into(), 64);
        regs.insert("%tid.x".into(), (tid % 64) as u64);
        let mut stored = None;
        let mut pc = 0;
        let mut steps = 0u64;
        while pc < body.len() {
            steps += 1;
            assert!(steps < 1_000_000, "runaway PTX");
            let line = body[pc].trim_end_matches(';');
            pc += 1;
            if line.ends_with(':') {
                continue;
            }
            let (guard, line) = match line.strip_prefix('@') {
                Some(rest) => {
                    let (p, rest) = rest.split_once(' ').unwrap();
                    (Some(p.to_string()), rest)
                }
                None => (None, line),
            };
            if let Some(p) = guard
                && !preds[&p]
            {
                continue;
            }
            let (op, args) = line.split_once(' ').unwrap_or((line, ""));
            let args: Vec<&str> = args.split(',').map(str::trim).collect();
            let val = |a: &str, regs: &HashMap<String, u64>| -> u64 {
                match regs.get(a) {
                    Some(v) => *v,
                    None => a
                        .parse::<u64>()
                        .unwrap_or_else(|_| panic!("operand {a}")),
                }
            };
            let v32 = |a: &str, regs: &HashMap<String, u64>| val(a, regs) as u32;
            match op {
                "ld.param.u64" => {
                    regs.insert(args[0].into(), 0x1000);
                }
                "ld.param.u32" => {
                    regs.insert(args[0].into(), n as u64);
                }
                "mov.u32" => {
                    let v = v32(args[1], &regs);
                    regs.insert(args[0].into(), v as u64);
                }
                "mad.lo.u32" => {
                    let v = v32(args[1], &regs)
                        .wrapping_mul(v32(args[2], &regs))
                        .wrapping_add(v32(args[3], &regs));
                    regs.insert(args[0].into(), v as u64);
                }
                "setp.ge.u32" | "setp.lt.u32" => {
                    let (a, b) = (v32(args[1], &regs), v32(args[2], &regs));
                    let t = if op == "setp.ge.u32" { a >= b } else { a < b };
                    preds.insert(args[0].into(), t);
                }
                "bra" => pc = labels[args[0]],
                "xor.b32" | "or.b32" | "shl.b32" | "shr.u32" | "mul.lo.u32" | "add.u32" => {
                    let (a, b) = (v32(args[1], &regs), v32(args[2], &regs));
                    let v = match op {
                        "xor.b32" => a ^ b,
                        "or.b32" => a | b,
                        "shl.b32" => a << b,
                        "shr.u32" => a >> b,
                        "mul.lo.u32" => a.wrapping_mul(b),
                        _ => a.wrapping_add(b),
                    };
                    regs.insert(args[0].into(), v as u64);
                }
                "cvta.to.global.u64" => {
                    let v = val(args[1], &regs);
                    regs.insert(args[0].into(), v);
                }
                "mul.wide.u32" => {
                    let v = v32(args[1], &regs) as u64 * v32(args[2], &regs) as u64;
                    regs.insert(args[0].into(), v);
                }
                "add.u64" => {
                    let v = val(args[1], &regs) + val(args[2], &regs);
                    regs.insert(args[0].into(), v);
                }
                "st.global.u32" => {
                    let addr = val(args[0].trim_matches(|c| c == '[' || c == ']'), &regs);
                    assert_eq!(addr, 0x1000 + 4 * tid as u64, "stored at out[tid]");
                    stored = Some(v32(args[1], &regs));
                }
                "ret" => break,
                other => panic!("the test interpreter does not know {other}"),
            }
        }
        stored
    }

    #[test]
    fn gpu_honeypot_kernels_compute_the_known_answer() {
        for seed in [1u64, 0xdead_beef, rand::random()] {
            let k = GpuHoneypot::new(seed);
            assert_eq!(k.threads % GPU_GROUP, 0);
            assert!((1..32).contains(&k.r1) && (1..32).contains(&k.r2));
            let ptx = gpu_honeypot_ptx(&k);
            for tid in [0, 1, 63, 64, k.threads - 1] {
                assert_eq!(
                    run_ptx(&ptx, tid, k.threads),
                    Some(gpu_honeypot_value(&k, tid)),
                    "seed {seed:x} thread {tid}"
                );
            }
            // Threads past the end store nothing.
            assert_eq!(run_ptx(&ptx, k.threads, k.threads), None);
            // The ops of the rounds, run on the CPU, are the reference's.
            let i = 77u32;
            let mut regs = std::collections::HashMap::from([
                ("a", k.a ^ i),
                ("b", k.b ^ i.wrapping_mul(k.m)),
                ("t", 0u32),
                ("u", 0u32),
            ]);
            for r in 0..k.rounds {
                regs.insert("t", r.wrapping_mul(0x9e37_79b9));
                for op in round_ops(&k) {
                    let (d, v) = match op {
                        Op::Xor(d, a, b) => (d, regs[a] ^ regs[b]),
                        Op::XorK(d, a, c) => (d, regs[a] ^ c),
                        Op::Shr(d, a, c) => (d, regs[a] >> c),
                        Op::Shl(d, a, c) => (d, regs[a] << c),
                        Op::Or(d, a, b) => (d, regs[a] | regs[b]),
                        Op::MulK(d, a, c) => (d, regs[a].wrapping_mul(c)),
                    };
                    regs.insert(d, v);
                }
            }
            assert_eq!(regs["a"] ^ regs["b"], gpu_honeypot_value(&k, i));
        }
    }

    #[test]
    fn gpu_honeypots_differ_and_fit() {
        let a = builtin_webgpu(1);
        let b = builtin_webgpu(2);
        assert_ne!(a.wat, b.wat);
        assert_ne!(a.stdout, b.stdout);
        assert_eq!(a.stdout.len(), 17);
        let (cmd, out) = builtin_cuda(3);
        assert_eq!(cmd[..2], ["python3", "-c"]);
        assert!(cmd[2].contains("pumasi_honeypot"));
        assert_eq!(out, GpuHoneypot::new(3).stdout());
        assert!(CUDA_HONEYPOT_IMAGE.contains("@sha256:"));
        // The largest kernel's values fit the module's three pages.
        let biggest = (0..2000u64)
            .map(|s| GpuHoneypot::new(s).threads)
            .max()
            .unwrap();
        assert!(65536 + biggest * 4 <= 3 * 65536, "{biggest}");
        // The fold is the program's: start, xor, multiply, in order.
        let k = GpuHoneypot::new(9);
        assert_eq!(
            gpu_honeypot_fold(&k, [1, 2]),
            ((k.start ^ 1).wrapping_mul(k.mul) ^ 2).wrapping_mul(k.mul)
        );
    }

    /// The CUDA honeypot's Python, run against a stand-in for the driver
    /// that computes the kernel on the CPU: what it prints is the known
    /// answer. Skipped where there is no `python3`.
    #[test]
    fn the_cuda_honeypot_script_folds_and_prints_the_answer() {
        let (cmd, out) = builtin_cuda(11);
        let k = GpuHoneypot::new(11);
        let values: Vec<String> = (0..k.threads)
            .map(|i| gpu_honeypot_value(&k, i).to_string())
            .collect();
        // A ctypes CDLL stand-in: every call succeeds, and the copy back
        // fills the array with the reference values.
        let shim = format!(
            "import ctypes, sys\nV = [{}]\nclass F:\n    def __init__(self, name): self.name = name\n    def __call__(self, *a):\n        if self.name == 'cuMemcpyDtoH_v2':\n            for i, v in enumerate(V): a[0][i] = v\n        return 0\nclass L:\n    def __init__(self, *a): pass\n    def __getattr__(self, name): return F(name)\nctypes.CDLL = L\nexec(sys.argv[1])\n",
            values.join(",")
        );
        let run = std::process::Command::new("python3")
            .arg("-c")
            .arg(&shim)
            .arg(&cmd[2])
            .output();
        let Ok(run) = run else {
            eprintln!("skipped: no python3");
            return;
        };
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.stdout, out);
    }

    #[test]
    fn builtins_differ_every_time() {
        let a = builtin_wasm(1);
        let b = builtin_wasm(2);
        assert_ne!(a.wat, b.wat);
        assert_eq!(a.stdout.len(), 17);
        let (cmd, out) = builtin_shell(3);
        assert_eq!(cmd[0], "sh");
        assert!(out.ends_with(b"\n"));
        assert_ne!(builtin_shell(4).1, out);
    }
}
