//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`larp_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. Entries go through
//! `larp-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use larp_pipeline::{Cache, CacheKey, Converter};
use larp_shader::emit::{HostShader, PromoCbv, StaticSampler, UserData};
use larp_shader::resource::RootIndexedView;
use larp_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Sidecar file beside the shader cache listing pixel shader hashes learned from prior
/// AMD device removals (`larp_shader::emit::set_learned_no_live_quads`), one 16-hex hash per line.
const LEARNED_NO_LIVE_QUADS_FILE: &str = "no-live-quads-learned.txt";

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    let learned_path = dir.join(LEARNED_NO_LIVE_QUADS_FILE);
    let learned: Vec<u64> = std::fs::read_to_string(&learned_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            (trimmed.len() == 16)
                .then(|| u64::from_str_radix(trimmed, 16).ok())
                .flatten()
        })
        .collect();
    if !learned.is_empty() {
        tracing::info!(
            programs = %learned.iter().map(|h| format!("{h:016x}")).collect::<Vec<_>>().join(","),
            "shader translation: pixel programs an earlier run removed the device at leave at the kill (AMD, {LEARNED_NO_LIVE_QUADS_FILE})"
        );
    }
    larp_shader::emit::set_learned_no_live_quads(learned);
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "shader cache: cannot be opened, every shader is translated afresh"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`larp_shader::sources`: the rules by hash are not among them, each
/// program's key takes its own, [`cached`]), of this file (the entries' encoding), of
/// the package version, and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `LARP_` switch a translation reads, `larp_shader::SWITCHES`).
fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        // The HDR join's settings (`LARP_HDR_JOIN`) reach the translator before any translation is keyed.
        let _ = crate::hdr::hdr_enabled();
        let limit = larp_shader::emit::loop_limit();
        if limit != larp_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "LARP_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut hash = blake3::Hasher::new();
        // The translator's sources come as the digest its build script makes
        // (`larp_shader::sources` now names files, not their text).
        hash.update(&larp_shader::TRANSLATOR_DIGEST);
        for source in [include_str!("shader_cache.rs")] {
            hash.update(&(source.len() as u64).to_le_bytes());
            hash.update(source.as_bytes());
        }
        hash.update(env!("CARGO_PKG_VERSION").as_bytes());
        // Epoch-2 shader cache salt: separates native 16-bit MS/PS + bit-29..30 packed_shifts + Stage B/C blobs from Epoch-1.
        hash.update(b"epoch3-w32-d2s3-v1");
        let bank0 = crate::pipeline::cs_canon::cs_bank0();
        hash.update(&[u8::from(bank0.s23()), u8::from(bank0.single_root())]);
        hash.update(&limit.to_le_bytes());
        // So are the view heap's null slot (it differs by host GPU) and the
        // null slot that ends the title's slots there (it follows from the
        // host's own regions, `descriptor/host.rs`): a translation cached
        // with another clamp must not be served.
        crate::descriptor::host::probe_view_limit();
        hash.update(&larp_shader::emit::view_heap_limit().to_le_bytes());
        hash.update(&larp_shader::emit::view_title_limit().to_le_bytes());
        // And whether the host runs waves of 32 (wave64 programs are made
        // for them then): known once the host is made, as it is now.
        hash.update(&[u8::from(larp_shader::emit::host_uses_wave32())]);
        // And whether the host is NVIDIA's (USER_ZERO), AMD's (max/min & RTZ f16),
        // or supports SM 6.2 native 16-bit shader ops.
        hash.update(&[
            u8::from(larp_shader::emit::host_nvidia()),
            u8::from(larp_shader::emit::host_is_amd()),
            u8::from(larp_shader::emit::host_native_16bit()),
            u8::from(larp_shader::emit::heap_first_lane()),
            u8::from(larp_shader::emit::bvh_fences_enabled()),
        ]);
        // So are the switches a translation reads: without them here a
        // run with a translator switch set is served the translations an
        // earlier run of the same executable cached with the switch unset.
        for name in larp_shader::SWITCHES {
            hash.update(name.as_bytes());
            hash.update(b"=");
            if let Some(value) = std::env::var_os(name) {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
        }
        // Active `LARP_NO_LIVE_QUADS` selection for this host (None on NVIDIA when unset).
        if let Some(value) = larp_shader::emit::no_live_quads_key() {
            hash.update(b"LARP_NO_LIVE_QUADS=");
            hash.update(value.as_bytes());
            hash.update(&[0]);
        }
        // The instruction reverter's rules (`LARP_SHADER_REVERT`), only when any is on: with none the key
        // is the one it was before the reverter existed, so a cache made without it stays good.
        let revert = larp_shader::emit::shader_revert();
        if revert != 0 {
            hash.update(b"LARP_SHADER_REVERT=");
            hash.update(&revert.to_le_bytes());
            // The rules' version: raise it when a rule changes what it writes for switches that already exist.
            hash.update(b"rules-v2");
        }
        // And which clean-up passes ran over the translated code.
        hash.update(&larp_shader::emit::shader_opt().to_le_bytes());
        hash.update(&[u8::from(larp_shader::emit::sink_lca())]);
        // Epoch 2 cache salt + native 16-bit inter-stage IO isolation so stale
        // 32-bit PS blobs can never mix with 16-bit MS/PS blobs.
        hash.update(b"crown-epoch2-stageb-v1");
        hash.update(&larp_shader::emit::host_float_bits().to_le_bytes());
        hash.update(&[
            u8::from(larp_shader::emit::mesh_f16_intrinsic_sram_enabled()),
            u8::from(larp_shader::emit::mesh_fp16_io_enabled()),
            u8::from(larp_shader::emit::load_vectorize_align_enabled()),
            u8::from(larp_shader::emit::w5_e2_lds_preload_enabled()),
            u8::from(larp_shader::emit::rayquery_dead_lds_enabled()),
            u8::from(larp_shader::emit::w14_mesh_workgroup_fold_enabled()),
            u8::from(larp_shader::emit::w14_mesh_workgroup_fold_v2_enabled()),
            u8::from(larp_shader::emit::w14_finite_legacy_mul_enabled()),
        ]);
        *hash.finalize().as_bytes()
    })
}

/// Exact record selected at translation time, including thread-local
/// translation settings already reflected in its key. Reading never translates.
pub(crate) struct CacheEntry {
    path: PathBuf,
    key: CacheKey,
    len: usize,
    // The cache whose pack file holds the record (`LARP_PACKFILE_CACHE=1`); none: the record is the
    // file at `path`.
    pack: Option<Cache>,
}

impl CacheEntry {
    #[cfg(test)]
    pub(crate) fn test_path(&self) -> &std::path::Path {
        &self.path
    }

    pub(crate) fn read_dxil(&self) -> Option<Vec<u8>> {
        let record = match &self.pack {
            Some(cache) => cache.get_bytes(&self.key)?,
            None => {
                let file = std::fs::File::open(&self.path).ok()?;
                if file.metadata().ok()?.len() != self.len as u64 {
                    return None;
                }
                let mut record = Vec::with_capacity(self.len);
                file.take(self.len as u64 + 1).read_to_end(&mut record).ok()?;
                record
            }
        };
        if record.len() != self.len {
            return None;
        }
        let payload = checked_payload(&self.key, &record)?;
        // VSH2 starts with its magic, stage, and a length-prefixed DXIL block.
        if !payload.starts_with(MAGIC) {
            return None;
        }
        let len = u32::from_le_bytes(payload.get(8..12)?.try_into().ok()?) as usize;
        Some(payload.get(12..)?.get(..len)?.to_vec())
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf, dxil: &[u8]) -> Self {
        let converter = Translate {
            id: "shed-test.dxil",
            translate: |_: &[u8]| -> Result<HostShader, String> { unreachable!() },
            ran: AtomicBool::new(false),
        };
        let key = CacheKey::new(&converter, dxil);
        let mut payload = MAGIC.to_vec();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        payload.extend_from_slice(dxil);
        let record = [&record_tag(&key, &payload).as_bytes()[..], &payload].concat();
        std::fs::write(&path, &record).unwrap();
        Self { path, key, len: record.len(), pack: None }
    }
}

type Translation = (HostShader, Option<CacheEntry>);

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<Translation, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate(c).map_err(|e| e.to_string());
    translation(container, "shader.dxil", translate)
}

/// The quad mask variant of a pixel program's translation
/// (`larp_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<Translation, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_quad_masked(c).map_err(|e| e.to_string());
    translation(container, "shader-quad-mask.dxil", translate)
}

fn translation(
    container: &[u8],
    id: &'static str,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<Translation, String> {
    match CACHE.get() {
        Some(cache) => cached(
            cache,
            id,
            build(),
            larp_shader::emit::host_uses_wave32(),
            u8::from(larp_shader::emit::differs_by_diagnostics(container))
                | (u8::from(larp_shader::emit::learned_no_live_quads_takes(container)) << 1),
            &larp_shader::emit::rules_for(container),
            container,
            translate,
        ),
        None => translate(container).map(|shader| (shader, None)),
    }
}

/// The cache entry's converter: the build, host wave mode, diagnostics mark,
/// rules and container in ([`KEYED`] bytes before the container), the encoded
/// translation out. `ran` tells a miss from a hit.
struct Translate<F> {
    /// The converter's name: the translation or its quad mask variant.
    id: &'static str,
    translate: F,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        self.id
    }
    fn version(&self) -> u32 {
        // Version 1 did not distinguish translations made for 32-lane hosts;
        // Version 3 binds each record to its lookup key with a BLAKE3 tag (VSH2).
        3
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[KEYED..]).map_err(anyhow::Error::msg)?;
        let _zone = larp_tracy::zone!("shader cache: encode");
        Ok(seal(&CacheKey::new(self, input), &shader))
    }
}

/// The key's bytes before the container: the build, the host wave mode, the
/// diagnostics mark and the rules.
const KEYED: usize = 32 + 1 + 1 + 32;

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`larp_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`larp_shader::emit::rules_for`).
fn cached(
    cache: &Cache,
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    program_flags: u8,
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<Translation, String> {
    let single_root = larp_shader::emit::cs_single_root_enabled();
    let gfx_title = larp_shader::emit::gfx_static_sampler_root_enabled();
    let input = [&build[..], &[u8::from(wave32)], &[program_flags], &rules[..], container].concat();
    debug_assert_eq!(input.len(), KEYED + container.len());
    let converter = Translate {
        id,
        translate,
        ran: AtomicBool::new(false),
    };
    let key = CacheKey::new(&converter, &input);
    // With the pack files (`LARP_PACKFILE_CACHE=1`) the record is read and written as bytes there (legacy files still
    // read and moved in).
    if cache.packfile_enabled() {
        for _ in 0..2 {
            let record = cache
                .get_or_convert_bytes(&converter, &input)
                .map_err(|e| format!("{e:#}"))?;
            let read = {
                let _zone = larp_tracy::zone!("shader cache: read");
                unseal(&key, &record).filter(|shader| numbered_for_lookup(shader, single_root, gfx_title))
            };
            if let Some(shader) = read {
                let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                    (&MISSES, "translated and cached")
                } else {
                    (&HITS, "from the cache")
                };
                counter.fetch_add(1, Ordering::Relaxed);
                tracing::trace!(key = %key.to_hex(), "shader cache: {what}");
                let entry = CacheEntry { path: cache.path_for(&key), key, len: record.len(), pack: Some(cache.clone()) };
                return Ok((shader, Some(entry)));
            }
            tracing::debug!(key = %key.to_hex(), "shader cache: entry unreadable, translated again");
            cache.remove(&key);
        }
        MISSES.fetch_add(1, Ordering::Relaxed);
        return (converter.translate)(container).map(|shader| (shader, None));
    }
    for _ in 0..2 {
        let path = cache
            .get_or_convert(&converter, &input)
            .map_err(|e| format!("{e:#}"))?;
        let read = {
            let _zone = larp_tracy::zone!("shader cache: read");
            std::fs::read(&path)
                .ok()
                .and_then(|b| unseal(&key, &b).map(|shader| (shader, b.len())))
                .filter(|(shader, _)| numbered_for_lookup(shader, single_root, gfx_title))
        };
        if let Some((shader, len)) = read {
            let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(path = %path.display(), "shader cache: {what}");
            return Ok((shader, Some(CacheEntry { path, key, len, pack: None })));
        }
        tracing::debug!(path = %path.display(), "shader cache: entry unreadable, translated again");
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container).map(|shader| (shader, None))
}

fn numbered_for_lookup(shader: &HostShader, single_root: bool, gfx_title: bool) -> bool {
    let title_samplers = if shader.stage == HwStage::Cs { single_root } else { gfx_title };
    let title_numbers_apply = shader.static_samplers.iter().all(|s| s.title_index().is_some());
    if shader.global_sampler_regs {
        title_samplers
    } else {
        !title_samplers || shader.static_samplers.is_empty() || !title_numbers_apply
    }
}

fn numbered_as_its_dxil(shader: &HostShader) -> bool {
    let expected = shader.declared_samplers().into_iter().map(|(reg, _)| reg);
    crate::shader_replace::sampler_registers(&shader.dxil).is_some_and(|declared| expected.eq(declared))
}

const RECORD_TAG_DOMAIN: &[u8] = b"larp-shader-cache-record-v1";

fn record_tag(key: &CacheKey, payload: &[u8]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(&(RECORD_TAG_DOMAIN.len() as u64).to_le_bytes());
    hash.update(RECORD_TAG_DOMAIN);
    let hex = key.to_hex();
    hash.update(&(hex.len() as u64).to_le_bytes());
    hash.update(hex.as_bytes());
    hash.update(&(payload.len() as u64).to_le_bytes());
    hash.update(payload);
    hash.finalize()
}

fn seal(key: &CacheKey, shader: &HostShader) -> Vec<u8> {
    let payload = encode(shader);
    [&record_tag(key, &payload).as_bytes()[..], &payload].concat()
}

fn checked_payload<'a>(key: &CacheKey, record: &'a [u8]) -> Option<&'a [u8]> {
    let (tag, payload) = record.split_first_chunk::<{ blake3::OUT_LEN }>()?;
    (record_tag(key, payload) == *tag).then_some(payload)
}

fn unseal(key: &CacheKey, record: &[u8]) -> Option<HostShader> {
    decode(checked_payload(key, record)?)
}

// Records carry `UserData::sparse`, so a new tag; VSB4: they also
// carry the translator's store provenance.
const MAGIC: &[u8; 4] = b"VSB4";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword, u.sparse] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    word(&mut out, s.flat_tables.len() as u32);
    for &(slot, min_entries) in &s.flat_tables {
        word(&mut out, u32::from(slot));
        word(&mut out, min_entries);
    }
    word(&mut out, s.promo_cbvs.len() as u32);
    for c in &s.promo_cbvs {
        word(&mut out, u32::from(c.reg));
        word(&mut out, u32::from(c.table_slot));
        word(&mut out, u32::from(c.entry_idx));
        word(&mut out, c.max_bytes);
    }
    word(&mut out, u32::from(s.global_sampler_regs));
    // The store provenance (`LARP_STORE_PROVENANCE`).
    let stores = &s.store_provenance;
    word(&mut out, u32::from(stores.store_flags));
    word(&mut out, u32::from(stores.accesses_resources));
    word(&mut out, stores.written_table_uavs.len() as u32);
    for &(slot, offset, kind) in &stores.written_table_uavs {
        word(&mut out, u32::from(slot));
        word(&mut out, offset);
        word(&mut out, kind as u32);
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
            // (The place before dense packing.)
            sparse: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.word()? as usize;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut flat_tables = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        flat_tables.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut promo_cbvs = Vec::with_capacity(n.min(16));
    for _ in 0..n {
        promo_cbvs.push(PromoCbv {
            reg: u8::try_from(r.word()?).ok()?,
            table_slot: u8::try_from(r.word()?).ok()?,
            entry_idx: u16::try_from(r.word()?).ok()?,
            max_bytes: r.word()?,
        });
    }
    let global_sampler_regs = match r.word()? {
        0 => false,
        1 if static_samplers.iter().all(|s| s.title_index().is_some()) => true,
        _ => return None,
    };
    // The store provenance, read back (VSB4).
    use larp_shader::emit::{StoreKind, StoreProvenance};
    let store_flags = u16::try_from(r.word()?).ok().filter(|f| f & !StoreProvenance::ALL_FLAGS == 0)?;
    let accesses_resources = match r.word()? {
        0 if store_flags == 0 => false,
        1 => true,
        _ => return None,
    };
    let n = r.word()? as usize;
    let mut written_table_uavs = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        let slot = u8::try_from(r.word()?).ok()?;
        let offset = r.word()?;
        let (kind, flag) = match r.word()? {
            0 => (StoreKind::Buffer, StoreProvenance::STORES_FIXED_TABLE_BUF),
            1 => (StoreKind::Image, StoreProvenance::STORES_FIXED_TABLE_IMG),
            _ => return None,
        };
        let place = (slot, offset, kind);
        if store_flags & flag == 0 || written_table_uavs.last().is_some_and(|last| *last >= place) {
            return None;
        }
        written_table_uavs.push(place);
    }
    let shader = HostShader {
        store_provenance: StoreProvenance { store_flags, accesses_resources, written_table_uavs },
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        global_sampler_regs,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        slot_views,
        flat_tables,
        promo_cbvs,
    };
    (r.0.is_empty() && numbered_as_its_dxil(&shader)).then_some(shader)
}

#[cfg(test)]
#[path = "../../larp-shader/tests/page_boundaries/dispatch.rs"]
mod page_boundary;

#[cfg(test)]
#[test]
#[ignore = "requires D3D12 with shader model 6.6"]
fn page_boundary_shader_cache_replays_dispatch() {
    use larp_shader::emit::{self, host::Host};

    let host = Host::new().expect("D3D12 host");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("larp-shader-boundary-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("create empty shader cache");
    let lookup = |cache: &Cache, container: &[u8], translate: fn(&[u8]) -> Result<HostShader, String>| {
        let build = build();
        cached(
            cache,
            "shader.dxil",
            build,
            emit::host_uses_wave32(),
            u8::from(emit::differs_by_diagnostics(container)),
            &emit::rules_for(container),
            container,
            translate,
        )
        .expect("load shader translation").0
    };

    let before = counts();
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |bytes| emit::translate(bytes).map_err(|e| e.to_string()))
    });
    assert_eq!(counts(), (before.0, before.1 + 1), "cold dispatch must translate");

    let cache = Cache::open(&dir).expect("reopen populated shader cache");
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |_| panic!("disk cache did not serve the translation"))
    });
    assert_eq!(counts(), (before.0 + 1, before.1 + 1), "warm dispatch must load from disk");
    std::fs::remove_dir_all(dir).expect("remove test shader cache");
}

#[cfg(test)]
#[test]
#[ignore = "requires a real D3D12 device with Shader Model 6.6"]
fn d3d12_shed_dxil_recreates_pso_and_matches_dispatch() {
    use larp_shader::emit::host::Host;
    const CHILD: &str = "LARP_TEST_SHED_DXIL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "shader_cache::d3d12_shed_dxil_recreates_pso_and_matches_dispatch",
                "--include-ignored", "--nocapture"])
            .env(CHILD, "1")
            .env("LARP_SHED_DXIL", "1")
            .env_remove("LARP_WARP")
            .env("LARP_SHADER_REPLACE", "0")
            .status()
            .unwrap();
        assert!(status.success(), "D3D12 shed child exited with {status}");
        return;
    }
    crate::shader_replace::open().expect("init shader_replace");
    let host = Host::new().expect("D3D12 hardware host");
    let path = std::env::temp_dir().join(format!("larp-d3d12-shed-{}", std::process::id()));
    use_shader_cache(path.clone());
    let container = page_boundary::boundary_shader(page_boundary::Operation::GlobalLoad, 2, true);
    crate::pipeline::shed_tests::check_recreated_pipelines(&container, |shader| {
        page_boundary::resident_boundary_load(&host, |guest| {
            assert_eq!(guest, container);
            shader
        });
    });
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(test)]
fn title_numbered(stage: HwStage) -> HostShader {
    HostShader {
        stage,
        dxil: Vec::new(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: StaticSampler::title().take(1).collect(),
        global_sampler_regs: true,
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0; 2],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
        flat_tables: Vec::new(),
        promo_cbvs: Vec::new(),
    }
}

#[cfg(test)]
#[test]
fn title_numbered_lookups_follow_the_stage_root_switch() {
    let ps = title_numbered(HwStage::Ps);
    assert!(numbered_for_lookup(&ps, false, true));
    assert!(!numbered_for_lookup(&ps, true, false));
    let cs = title_numbered(HwStage::Cs);
    assert!(numbered_for_lookup(&cs, true, false));
    assert!(!numbered_for_lookup(&cs, false, true));
}
