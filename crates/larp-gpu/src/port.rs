//! `LARP_PORT_FILL=1` with `LARP_PLAIN_VIEWS=1`, off by default: the table fill's words taken where the table is filled.
//!
//! The title fills a view table whole and binds it in the same call, on the same thread
//! (`crate::tablefill`). Where every entry of the table is one a list needs nothing of but a word
//! (`crate::descriptor::stage::fast`: bytes and constants of the fed heap by their place, a plain view by its
//! slot), the words are taken here, once, by the thread that filled the table, while its records are in that
//! thread's cache, and written down with the bind. The translating thread then has the table's list with no pass
//! over the records (`crate::draw`'s `State::stand_ported`). In a table with other entries too, only those are
//! left to the bind's walk (`State::stand`).
//!
//! The slots named here stay with their views until the list's submission has run: the notes hold a place in the
//! order of lists from before the first look (`crate::defer::Notes::port_live`), and the state that replays them
//! takes it over (`State::port_words`).
//!
//! A table's word for a buffer view's slot carries the view's raw shift (`crate::draw`'s
//! `pack_table_word`): every slot word taken here is packed so, as the bind's general path packs it.

use std::cell::RefCell;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{Mutex, OnceLock};

use crate::descriptor::stage;
use crate::tablefill::{self, Described};

/// Whether fills are ported (`LARP_PORT_FILL=1`, and the plain views it rests on).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = stage::plain_on() && std::env::var("LARP_PORT_FILL").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                "bandaid ported fill: a table whose every entry is plain has its words taken at the title's bind, \
                 by the thread that filled it; its list is built with no walk (LARP_PORT_FILL=1)"
            );
        }
        on
    })
}

/// The words before a table's own in what [`fill`] writes: the table's address (two), the view heap it was
/// read with (two), its size in slots, how many entries name bytes by their place, how many are left to the
/// bind's walk, how many entries its layout names, and the version of the heap's words (plus one) its words
/// were also written in, at the table's own place ([`native`]; 0: not written).
pub(crate) const HEAD: usize = 9;

/// `LARP_TABLE_NATIVE` (with the ported fill; off by default): `1`, a table whose every entry is plain has its
/// words written at its fill into the heap's words (`HostHeap::words`), at the table's own place, and a stage
/// whose tables all are such reads them there: its bind passes each table's offset and builds no list. `check`,
/// the same, and how long a table's place went unwritten before each fill is counted. 0: off.
pub(crate) fn native() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        let mode = match std::env::var("LARP_TABLE_NATIVE").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("check") => 2,
            _ => 0,
        };
        if mode != 0 && !on() {
            tracing::warn!("LARP_TABLE_NATIVE: needs LARP_PORT_FILL=1 and LARP_PLAIN_VIEWS=1, it is off");
            return 0;
        }
        mode
    })
}

/// The word of slot `index` of `host` in a table's list: a buffer view's slot packed with its raw shift, as the
/// bind's general path writes it (`crate::draw`'s `pack_table_word`); a texture view's as it is.
#[inline]
fn slot_word(index: u32, texture: bool, host: &crate::descriptor::host::HostHeap) -> u32 {
    if texture { index } else { crate::draw::pack_table_word(index, host) }
}

/// How many versions a heap's words have (`HostHeap::words`): the fills of one frame write one, and it is
/// written again `VERSIONS` frames later at the soonest, and only once the card has run every list of the frame
/// that wrote it ([`version`]). The title uses a table's memory again after as little as one frame (counted,
/// run natv1: a tenth of the fills write a place written 1 to 7 frames before), while the card may still be
/// running the lists that read it: read in the title's place, those draws showed another frame's tables.
pub(crate) const VERSIONS: usize = 8;

/// The dwords after the title's slots in each version: where the words of tables that are not written at a
/// fill are put for the frame ([`persistent`]). 2^19 (was 2^17). With flat tables on 256 bytes the spare
/// dwords ran out every frame (CN4: 268k lists of 40 s found no room and went to the walk); 2 MB a version, 16
/// MB in all.
pub(crate) const SPARE: u32 = 1 << 19;

const NO_VERSION: u32 = u32::MAX;
/// The frame (plus one) [`CUR`] is of; the version its fills write, or [`NO_VERSION`].
static CUR_FRAME: stage::Lone<AtomicU64> = stage::Lone(AtomicU64::new(0));
static CUR: stage::Lone<AtomicU32> = stage::Lone(AtomicU32::new(NO_VERSION));
/// By version: the frame (plus one) that last wrote it; the next free dword of its spare ones.
static USED: stage::Lone<[AtomicU64; VERSIONS]> = stage::Lone([const { AtomicU64::new(0) }; VERSIONS]);
static SPARE_NEXT: stage::Lone<[AtomicU32; VERSIONS]> = stage::Lone([const { AtomicU32::new(0) }; VERSIONS]);
/// By frame modulo [`VERSIONS`]: a frame (plus one) and the host submissions started when it ended.
static ENDED: Mutex<[(u64, u64); VERSIONS]> = Mutex::new([(0, 0); VERSIONS]);

/// The version this frame's tables are written in and read through; none while the version whose turn it is
/// may still be read by a list the card has not run (the frame's tables then take the bind's general path).
#[inline]
pub(crate) fn version() -> Option<usize> {
    let frame = crate::frame::current() + 1;
    if CUR_FRAME.0.load(Acquire) != frame {
        turn(frame);
    }
    match CUR.0.load(Acquire) {
        NO_VERSION => None,
        v => Some(v as usize),
    }
}

/// The first fill or bind of frame `frame` (plus one): the version of its turn is taken if every list that read
/// it has run. The lists of the frame that wrote it last were all sent by the end of the second frame after
/// it; the submissions started by then have all finished (`crate::host::submissions`).
#[cold]
fn turn(frame: u64) {
    let mut ended = ENDED.lock().unwrap_or_else(|e| e.into_inner());
    let before = CUR_FRAME.0.load(Acquire);
    if before == frame {
        return;
    }
    let (started, finished) = crate::host::submissions();
    if before != 0 {
        ended[before as usize % VERSIONS] = (before, started);
    }
    let v = frame as usize % VERSIONS;
    let used = USED.0[v].load(Relaxed);
    let free = used == 0
        || ended.iter().filter(|&&(f, _)| f >= used + 2).map(|&(_, s)| s).min().is_some_and(|sent| finished >= sent);
    // (No fill writes the old version from here: none first, then the frame, then the new one.)
    CUR.0.store(NO_VERSION, Release);
    CUR_FRAME.0.store(frame, Release);
    if free {
        USED.0[v].store(frame, Relaxed);
        SPARE_NEXT.0[v].store(0, Relaxed);
        CUR.0.store(v as u32, Release);
    } else {
        TURNS_REFUSED.fetch_add(1, Relaxed);
    }
}

static TURNS_REFUSED: AtomicU64 = AtomicU64::new(0);

/// A table placed for a frame: the version and the dword of its words there, its size in slots (1 at least),
/// and how many of its entries name bytes by their place.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Placed {
    pub(crate) version: u32,
    pub(crate) at: u32,
    pub(crate) len: u32,
    pub(crate) bytes: u32,
}

/// `words`, a table's list as a bind built it, copied into the spare dwords of version `version` of the words
/// of `host` (the host side of `heap`), for the stage that binds it to read it through the version's view with
/// the tables read in place: where it lies. None with no room left this frame.
pub(crate) fn spare(heap: &crate::descriptor::Heap, host: &crate::descriptor::host::HostHeap, words: &[u32], bytes: u32, version: u32) -> Option<Placed> {
    let len = u32::try_from(words.len()).ok()?;
    let (to, _, title) = host.words(version as usize, heap.count())?;
    // `LARP_FLAT_NATIVE`: each list on 256 bytes of the words (the version's first spare dword rounded
    // up, each list's length rounded up), so a flat table's view reads it where it lies.
    let (pad, take) = if flat_native() != 0 { (title.next_multiple_of(64) - title, len.next_multiple_of(64)) } else { (0, len) };
    let at = pad + SPARE_NEXT.0.get(version as usize)?.fetch_add(take, Relaxed);
    if at.checked_add(len)? > SPARE {
        bump(&PLACED[1]);
        return None;
    }
    // SAFETY: `len` of the version's spare dwords, taken above for this list alone.
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), to.add((title + at) as usize), len as usize) };
    mirrored(host, version as usize, (title + at) as usize, words.as_ptr(), len as usize);
    bump(&PLACED[0]);
    Some(Placed { version, at: title + at, len, bytes })
}

/// Check mode: lists built by the bind's walk (of transient tables, of persistent ones; of each, those carried
/// from the list of the fill before).
static BUILDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn walked_build(persistent: bool, carried: bool) {
    BUILDS[usize::from(persistent) + 2 * usize::from(carried)].fetch_add(1, Relaxed);
}

/// Whether every list sent in frame `frame` (plus one) or before has run on the card: the submissions started
/// by the end of the second frame after it have all finished (as [`turn`] asks of a version).
fn frame_ran(frame: u64) -> bool {
    let ended = ENDED.lock().unwrap_or_else(|e| e.into_inner());
    let (_, finished) = crate::host::submissions();
    ended.iter().filter(|&&(f, _)| f >= frame + 2).map(|&(_, s)| s).min().is_some_and(|sent| finished >= sent)
}

/// Views made once ([`once`]): by host heap and what the view is of (a host buffer, byte offset and bytes; or
/// a record's two words, with bytes `u32::MAX`), the slot, the frame (plus one) of the last use and a
/// resource the view holds; and the frame of the last sweep.
#[derive(Default)]
struct OnceViews {
    by: std::collections::HashMap<(usize, usize, u64, u32), (u32, u64, Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>)>,
    swept: u64,
}
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for OnceViews {}
static ONCE: Mutex<Option<OnceViews>> = Mutex::new(None);
/// The most views kept made (dynamic slots of the host heap, which lists take theirs from too).
const ONCE_MOST: usize = 1 << 14;
/// `LARP_ONCE_WIDE=1`, off by default: the most with the switch. Views of bytes of the fed heap are asked for
/// about a thousand new places a frame in play, more once a draw's program takes its entries as slots
/// (`LARP_REPLACE_LC`), and each is kept 16 frames: at 16,384 the map stands full.
const ONCE_MOST_WIDE: usize = 1 << 16;

/// Whether `LARP_ONCE_WIDE=1` is set ([`ONCE_MOST_WIDE`], and [`once`]'s sweeps).
fn once_wide() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_ONCE_WIDE").is_ok_and(|v| v.trim() == "1"))
}
/// Asks of [`constants_once`]: answered by a view kept, by a view made now; and refused: bytes flights write,
/// a copy that is not the card's own, a buffer object with a write lock open, off 256 bytes, no room for the
/// view, no slot. Then of [`bytes_once`]: answered by a view kept, made now, not made.
static ONCE_N: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];

/// The slot of `host` kept for the view `key` names, made once by `make` (given the slot: the resource the
/// view holds, or false for a view not made) and kept while it is used: the same view answers every table,
/// list and frame that reads it, as a view a PC title made at its creation would. A view not asked for 16
/// frames, whose last lists have run, gives its slot back at a sweep (when the kept views are at their most,
/// and every 512 frames). `n`: where in [`ONCE_N`] a view kept, made and not made are counted.
/// `LARP_FLAT_NATIVE`, promoted constant views: by view heap slot, the card address of a raw view made once
/// of constants ([`once_raw`]) with its 256-byte rows less one in the low 8 bits; 0 for a slot that holds no
/// such view. Read by a native bind of a stage whose program reads constants through a root view.
static ONCE_VA: OnceLock<Box<[AtomicU64]>> = OnceLock::new();
const ONCE_VA_SLOTS: usize = 1 << 21;

fn once_va_table() -> &'static [AtomicU64] {
    ONCE_VA.get_or_init(|| (0..ONCE_VA_SLOTS).map(|_| AtomicU64::new(0)).collect())
}

/// The card address and bytes of the raw view of constants made once at view heap slot `slot`.
pub(crate) fn once_va(slot: u32) -> Option<(u64, u64)> {
    let packed = ONCE_VA.get()?.get(slot as usize)?.load(Acquire);
    (packed != 0).then(|| (packed & !0xFF, ((packed & 0xFF) + 1) * 256))
}

fn once_va_set(slot: u32, packed: u64) {
    if flat_native() != 0
        && let Some(c) = once_va_table().get(slot as usize)
    {
        c.store(packed, Release);
    }
}

fn once(
    host: &crate::descriptor::host::HostHeap,
    key: (usize, u64, u32),
    n: [usize; 3],
    make: impl FnOnce(u32) -> Result<Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>, ()>,
) -> Option<u32> {
    let frame = crate::frame::current() + 1;
    let heap = std::ptr::from_ref(host) as usize;
    let key = (heap, key.0, key.1, key.2);
    let mut guard = ONCE.lock().unwrap_or_else(|e| e.into_inner());
    let views = guard.get_or_insert_with(OnceViews::default);
    if let Some(kept) = views.by.get_mut(&key) {
        kept.1 = frame;
        ONCE_N[n[0]].fetch_add(1, Relaxed);
        return Some(kept.0);
    }
    // `LARP_ONCE_WIDE=1`: one sweep a frame at most. Without the switch, as before: a map at its most is swept
    // at every ask that misses; a sweep that frees nothing leaves it full, so every later ask of the frame
    // sweeps all of it again under this lock, and every bind of every thread stands behind that (frames of 200
    // ms and more with a draw's program replaced). With it, a map over half its most is also swept every 8
    // frames with a shorter age: a view not asked for in the two frames before the newest frame whose lists have
    // all run (a persistent table's words are made again once 2 frames old, so none reads such a view), in place
    // of 16 frames.
    let wide = once_wide();
    let most = if wide { ONCE_MOST_WIDE } else { ONCE_MOST };
    let full = views.by.len() >= most;
    let pressed = wide && views.by.len() >= most / 2;
    if (full && (!wide || frame > views.swept)) || (pressed && frame >= views.swept + 8) || frame >= views.swept + 512 {
        views.swept = frame;
        // (One ask of the submissions for the whole sweep: the newest frame whose lists have all run.)
        let newest = if pressed { 3 } else { 16 };
        let age = if pressed { 2 } else { 0 };
        let ran = (frame.saturating_sub(64)..frame.saturating_sub(newest)).rev().find(|&f| frame_ran(f));
        if let Some(ran) = ran {
            views.by.retain(|k, kept| {
                let keep = k.0 != heap || kept.1 + age > ran;
                if !keep {
                    once_va_set(kept.0, 0);
                    host.release(kept.0, 1);
                    if let Some(resource) = kept.2.take() {
                        crate::host::retire(resource);
                    }
                }
                keep
            });
        }
    }
    let slot = if views.by.len() >= most { None } else { host.dynamic(1) };
    let Some(slot) = slot else {
        ONCE_N[n[2]].fetch_add(1, Relaxed);
        return None;
    };
    once_va_set(slot, 0);
    match make(slot) {
        Ok(resource) => {
            views.by.insert(key, (slot, frame, resource));
            ONCE_N[n[1]].fetch_add(1, Relaxed);
            Some(slot)
        }
        Err(()) => {
            host.release(slot, 1);
            ONCE_N[n[2]].fetch_add(1, Relaxed);
            None
        }
    }
}

/// A raw view of `bytes` bytes at `offset` of `buffer`, made once ([`once`]); the slot keeps the buffer.
fn once_raw(host: &crate::descriptor::host::HostHeap, buffer: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, offset: u64, bytes: u32) -> Option<u32> {
    use windows::core::Interface;
    once(host, (buffer.as_raw() as usize, offset, bytes), [0, 1, 7], |slot| {
        host.raw_at(slot, buffer, offset, u64::from(bytes));
        // SAFETY: a live buffer.
        let va = unsafe { buffer.GetGPUVirtualAddress() } + offset;
        if va.is_multiple_of(256) && (256..=65536).contains(&bytes) && bytes.is_multiple_of(256) {
            once_va_set(slot, va | u64::from(bytes / 256 - 1));
        }
        Ok(None)
    })
}

/// `LARP_TABLE_NATIVE`: the slot of a view made once ([`once`]) of the view record `r` names, one of `len`
/// bytes of the fed heap at `a` that the heap's view has no place for (they do not lie on 16 bytes): the view
/// the bind's general path makes of the record in a slot of each list, made here for all of them and for every
/// record that describes the same view.
/// The fed heap's card buffer lives for the run and its bytes go up through the feed: a list owes the view
/// nothing. None before the feed's buffer is made, or for a view the host cannot make.
pub(crate) fn bytes_once(host: &crate::descriptor::host::HostHeap, r: &[u64; 4], a: u64, len: u32) -> Option<u32> {
    if native() == 0 || !crate::heapfeed::made_holding(a, u64::from(len)) {
        return None;
    }
    // By what the view is (the title makes such a record anew each frame for the same bytes): the same view
    // for every record that describes it.
    let Some(view @ crate::descriptor::View::Placed(_, resource, desc)) = &crate::descriptor::record_view(r) else {
        ONCE_N[10].fetch_add(1, Relaxed);
        return None;
    };
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (resource, desc).hash(&mut h);
        h.finish()
    };
    once(host, (hash as usize, a, u32::MAX), [8, 9, 10], |slot| host.make_held(slot, view).map(Some).ok_or(())).map(|slot| slot_word(slot, false, host))
}

/// `LARP_TABLE_NATIVE`: the slot of a view made once ([`once_raw`]) of the constants of a table's constant
/// view of `size` bytes at `address`, where their bytes lie in a buffer on the card outside the fed heap:
/// memory the card owns (as `crate::draw`'s `table_constants` binds it where it is, on 256 bytes with the
/// view's room), or a buffer object's copy with no write lock open on the object (its bytes went up at the
/// lock's close, ahead of the next submission, as a plain view of the object reads them:
/// `stage::quick_plain`). The word is then one that every list reads with nothing owed: the slot keeps the
/// buffer. None for any other constants, which the bind's general path takes.
pub(crate) fn constants_once(host: &crate::descriptor::host::HostHeap, address: u64, size: u32) -> Option<u32> {
    if native() == 0 || address == 0 || size == 0 {
        return None;
    }
    let len = u64::from(size);
    let refuse = |which: usize| {
        ONCE_N[which].fetch_add(1, Relaxed);
        None
    };
    if crate::host::late() && crate::host::flights_write(address as usize, address as usize + size as usize) {
        return refuse(2);
    }
    let Some(shadow) = crate::shadow::find(address, len) else { return refuse(3) };
    match shadow.object_lock_open() {
        Some(true) if !stage::quiet_collecting() => return refuse(4),
        Some(_) => {
            if let Some(object) = shadow.uploaded_object() {
                stage::note_quiet(object);
            }
        }
        None => {
            if !(shadow.owned() && (crate::regions::owned(address as usize, size as usize) || crate::pieces::holds(address, len))) {
                return refuse(3);
            }
        }
    }
    let room = len.next_multiple_of(256);
    let Some(offset) = shadow.offset_in(address).filter(|at| at.is_multiple_of(256) && shadow.gpu(address).is_multiple_of(256)) else {
        return refuse(5);
    };
    if shadow.room(address) < room {
        return refuse(6);
    }
    once_raw(host, &shadow.buffer, offset, u32::try_from(room).ok()?)
}

/// `LARP_TABLE_NATIVE`: the slot of a view made once ([`once`]) of a placed shader view of a buffer whose
/// record carries no slot and no entry, where all it reads lies in a buffer object's copy with no write lock
/// open on the object (as `stage::quick_plain` takes a kept view of one): the view the bind's general path
/// makes for each list, made here for all of them. By what the view is and the copy it reads (an object made
/// later at the same memory has another copy). None for any other record.
pub(crate) fn placed_once(host: &crate::descriptor::host::HostHeap, r: &[u64; 4]) -> Option<u32> {
    if native() == 0 {
        return None;
    }
    let (view, from, to) = stage::placed_buffer_bare(r)?;
    let len = to.saturating_sub(from);
    if crate::heapfeed::holds(from, len) {
        // `LARP_FED_PLACED_ONCE=1`, off by default: bytes of the fed heap that the record does not carry (the
        // title made the view before the feed's card buffer was; PB5: one raw view of 288 MB of the heap in a few
        // persistent tables, which kept those tables from being placed, 0.88 lists stood a stage): the view made
        // once, as for a record that carries its bytes ([`bytes_once`]).
        if fed_placed_once()
            && let Some((a, bytes)) = stage::placed_fed_bytes(r)
        {
            let word = bytes_once(host, r, a, bytes);
            bump(&FED_PLACED[usize::from(word.is_none())]);
            return word;
        }
        return None;
    }
    let shadow = crate::shadow::find(from, len)?;
    if !matches!(shadow.object_lock_open(), Some(open) if !open || stage::quiet_collecting()) {
        ONCE_N[13].fetch_add(1, Relaxed);
        return None;
    }
    view_once(host, &view, &shadow, from, len)
}

/// `LARP_TABLE_NATIVE`: for a persistent table's words, which every list of a frame reads
/// ([`persistent_placed`]): the slot of a view made once ([`once`]) of the placed shader view of a buffer that
/// record `r` names, where a list owes its copy nothing but a hold (`Shadow::only_held`: memory the card owns,
/// the fed heap, pieces; a buffer object's copy with no write lock open). In place of the slot of the calling
/// thread's own view in its set (`stage::Fast::Framed`), which lasts only as long as that thread's lists.
fn framed_once(host: &crate::descriptor::host::HostHeap, r: &[u64; 4]) -> Option<u32> {
    let (view, from, to) = stage::placed_buffer(r, false)?;
    let len = to.saturating_sub(from);
    let shadow = crate::shadow::find(from, len)?;
    if !shadow.only_held() {
        ONCE_N[13].fetch_add(1, Relaxed);
        return None;
    }
    view_once(host, &view, &shadow, from, len)
}

/// The slot of a null view of the kind `view` is, made once ([`once`]): for a view the host refused, in place
/// of the null view of its kind the bind's general path makes in a slot of each list.
fn null_once(host: &crate::descriptor::host::HostHeap, view: &crate::descriptor::View) -> Option<u32> {
    use crate::descriptor::View;
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match view {
        View::Shader(resource, desc) => (0u8, crate::resource::buffer_bytes(*resource as crate::object::This).is_some(), desc.map(|d| (d[0], d[1]))).hash(&mut h),
        View::Unordered(resource, _, desc) => (1u8, crate::resource::buffer_bytes(*resource as crate::object::This).is_some(), desc.map(|d| (d[0], d[1]))).hash(&mut h),
        View::Placed(unordered, resource, desc) => (2u8, unordered, resource, desc).hash(&mut h),
        _ => return None,
    }
    let texture = crate::descriptor::host::is_texture_view(view);
    once(host, (h.finish() as usize, 0, u32::MAX - 2), [11, 12, 13], |slot| {
        host.make_null_for(slot, view);
        Ok(None)
    })
    .map(|slot| slot_word(slot, texture, host))
}

/// The view made once of `view`, a placed buffer view of `len` bytes at `from` in the copy `shadow`: by what
/// the view is and the copy it reads.
fn view_once(
    host: &crate::descriptor::host::HostHeap,
    view: &crate::descriptor::View,
    shadow: &std::sync::Arc<crate::shadow::Shadow>,
    from: u64,
    len: u64,
) -> Option<u32> {
    if shadow.offset_in(from).is_none() || shadow.left(from) < len {
        ONCE_N[13].fetch_add(1, Relaxed);
        return None;
    }
    if let Some(object) = shadow.uploaded_object() {
        stage::note_quiet(object);
    }
    let crate::descriptor::View::Placed(_, resource, desc) = view else { return None };
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (resource, desc).hash(&mut h);
        h.finish()
    };
    once(host, (hash as usize, shadow.id(), u32::MAX - 1), [11, 12, 13], |slot| host.make_held(slot, view).map(Some).ok_or(())).map(|slot| slot_word(slot, false, host))
}

/// `LARP_TABLE_SHARED=0` turns it off, to tell its part apart: with [`native`], a persistent table's words are
/// made once for every list ([`persistent_placed`]). `LARP_FLAT_NATIVE`: with `LARP_TABLE_NATIVE`, a stage that
/// reads its tables through flat root constant views (their translator's `W11-FLAT-TABLE-ULDC`) is bound
/// natively too: each flat table's words are copied from the processor's copy of the frame's words to a
/// 256-byte place of the list's scratch, in place of the bind's walk. `1` on; `check`: the walk still runs and
/// its words are compared with the copy's. Off by default.
pub(crate) fn flat_native() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        let mode = match std::env::var("LARP_FLAT_NATIVE").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("check") => 2,
            _ => 0,
        };
        if mode != 0 && native() == 0 {
            tracing::warn!("LARP_FLAT_NATIVE: needs LARP_TABLE_NATIVE, it is off");
            return 0;
        }
        if mode != 0 {
            tracing::info!(mode, "bandaid flat tables bound natively (LARP_FLAT_NATIVE)");
        }
        mode
    })
}

/// Whether the native path's counts for each stage are kept (`LARP_NATIVE_COUNTS=1`). Off by default: eight builders
/// adding 1 to one shared counter for every stage made that cache line the hottest place of `native_lists` (T7, 15
/// Dec: 42 % of its time on one `lock inc`).
pub(crate) fn counts_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_NATIVE_COUNTS").is_ok_and(|v| v.trim() == "1"))
}

/// One count of the native path, kept only with [`counts_on`].
#[inline]
pub(crate) fn bump(c: &AtomicU64) {
    if counts_on() {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Flat tables bound natively: copies made, words compared (check), compared words other than the walk's.
pub(crate) static FLAT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Check mode: flat tables by where they lie (in place, persistent, spare) and size (<=16, <=64, <=256, <=1024,
/// more) [0..15]; words by where [15..18]; the CPU copy other than the card's [18]; differing from the walk's
/// by where [19..22]; of those, the card's the same as the walk's [22].
pub(crate) static FLAT_SIZES: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];

/// The same `len` words written at dword `at` of version `version`'s words, into the processor's copy.
#[inline]
pub(crate) fn mirrored(host: &crate::descriptor::host::HostHeap, version: usize, at: usize, from: *const u32, len: usize) {
    if let Some(m) = host.words_copy(version) {
        // SAFETY: the copy has the same dwords as the words written at `at` (checked by the caller there).
        unsafe { std::ptr::copy_nonoverlapping(from, m.add(at), len) };
    }
}

pub(crate) fn shared_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_TABLE_SHARED").map_or(true, |v| v != "0"))
}

/// A persistent table's words as they were last asked for a version ([`persistent_placed`]): under what they
/// were made (the count of the title's writes into the table, the frame the version was taken for, the view
/// heap), where they lie (none where an entry of the table is not plain), how often they were asked so with an
/// entry not plain, the buffer objects whose copies its entries read, and the count of write locks opened on
/// objects when none of those was last seen open.
#[derive(Clone)]
struct Shared {
    /// The count of the title's writes into the table, the count of staged views that answer no more
    /// (`stage::moved`), the view heap.
    under: [u64; 3],
    /// The frame (plus one) the version they lie in was taken for.
    used: u64,
    placed: Option<Placed>,
    tries: u8,
    objects: std::sync::Arc<[std::sync::Arc<crate::bufobj::Object>]>,
    noted: (u64, u64),
    /// The words themselves and how many name bytes by their place, for the next frame's version; the frame
    /// they were made in.
    words: std::sync::Arc<[u32]>,
    bytes: u32,
    built: u64,
}
impl Shared {
    /// Where the words lie for a bind in `list` now. A write lock open on an object an entry reads is noted in
    /// the list, as a read of the object's copy by the bind's general path is (`HostList::note_open_use`: the
    /// object's bytes as they are then go up ahead of the list's submission); once per list until a lock opens.
    fn now(&mut self, list: &crate::host::HostList) -> Option<Placed> {
        let placed = self.placed?;
        if self.objects.is_empty() {
            return Some(placed);
        }
        // (The count first: every lock it includes shows in an object's own.)
        let noted = (list.id(), crate::bufobj::opened());
        if self.noted != noted {
            for object in self.objects.iter() {
                if object.lock_open() && list.note_open_use(object) {
                    SHARED_WHY[3].fetch_add(1, Relaxed);
                }
            }
            self.noted = noted;
        }
        Some(placed)
    }
    fn settled(&self) -> bool {
        self.placed.is_some() || self.tries >= SHARED_TRIES
    }
}
type SharedTable = [Option<Shared>; VERSIONS];
/// By the table's index and the version: the last answer of any thread.
static SHARED: Mutex<Vec<SharedTable>> = Mutex::new(Vec::new());
thread_local! {
    /// By the table's index and the version: the last answer this thread saw (read with no lock), and the
    /// words' vector.
    static SHARED_MINE: RefCell<(Vec<SharedTable>, Vec<u32>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}
/// Asks of [`persistent_placed`]: answered by what the thread saw last, by what another thread made; words
/// made and placed, made with an entry not plain, made with no room.
/// Then: copied from the words made for an earlier frame; made again as those were 2 frames old.
static SHARED_N: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
/// Words made again ([`persistent_placed`]) by what had changed first: the title's writes into the table, the
/// version's frame, the view heap; binds left to the general path for a write lock open on an object the table
/// reads; and words made again after an entry was not plain.
static SHARED_WHY: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// How often a table's words are made under the same counts while an entry is not plain (the bind's general
/// path stages a view at its first use: the next try finds it).
const SHARED_TRIES: u8 = 2;

/// `LARP_TABLE_NATIVE`: the words of the title's persistent table `i` at `table`, made once for every list
/// that reads version `version` and put in its spare dwords: made again only after the title writes into the
/// table (its own descriptor copy, `crate::tablefill::written`) or for the version of another frame. A bind
/// that finds them standing reads no record and builds no list. None where an entry of the table is not
/// plain, and while a write lock is open on a buffer object an entry reads: the bind's general path then
/// builds the table's list. The caller's notes are live in the order of lists, as [`fill`] asks.
pub(crate) fn persistent_placed(
    list: &crate::host::HostList,
    live: &stage::Live,
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    heap0: u64,
    table: u64,
    i: u32,
    version: u32,
) -> Option<Placed> {
    let v = version as usize;
    let used = USED.0.get(v)?.load(Relaxed);
    let under = [tablefill::writes(i), stage::moved(), heap0];
    let i = i as usize;
    let mine = SHARED_MINE.with(|m| {
        let mut m = m.borrow_mut();
        let s = m.0.get_mut(i)?[v].as_mut().filter(|s| s.under == under && s.used == used)?;
        Some(s.now(list))
    });
    if let Some(placed) = mine {
        hot(HOT_SHARED);
        return placed;
    }
    let mut all = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    if all.len() <= i {
        all.resize_with(i + 1, || std::array::from_fn(|_| None));
    }
    let frame = crate::frame::current();
    // The words made for an earlier frame's version, while nothing they were made under has changed (the
    // title wrote nothing into the table, no staged view stopped answering): copied into this version. Not
    // past the next frame: a staged view no list used for 4 frames is let go (`stage::sweep`), and making the
    // words is what uses the views they name.
    let carried = match all[i][v].as_ref().filter(|s| s.under == under && s.used == used) {
        Some(_) => None,
        None => all[i]
            .iter()
            .flatten()
            .filter(|s| s.under == under && s.placed.is_some() && s.built + 2 > frame)
            .max_by_key(|s| s.used)
            .cloned()
            .and_then(|from| {
                let placed = spare(heap, host, &from.words, from.bytes, version)?;
                Some(Shared { used, placed: Some(placed), noted: (0, 0), ..from })
            }),
    };
    let mut s = match (carried, all[i][v].as_ref().filter(|s| s.under == under && s.used == used && s.settled())) {
        (Some(s), _) => {
            SHARED_N[5].fetch_add(1, Relaxed);
            all[i][v] = Some(s.clone());
            s
        }
        (None, Some(s)) => {
            SHARED_N[1].fetch_add(1, Relaxed);
            s.clone()
        }
        (None, None) => {
            let tries = match &all[i][v] {
                Some(was) if was.under == under && was.used == used => {
                    SHARED_WHY[4].fetch_add(1, Relaxed);
                    was.tries + 1
                }
                _ => {
                    // Why not carried: by what changed first against the newest words there are.
                    match all[i].iter().flatten().max_by_key(|s| s.used) {
                        Some(was) => match (0..3).find(|&k| was.under[k] != under[k]) {
                            Some(k) => SHARED_WHY[k].fetch_add(1, Relaxed),
                            None => SHARED_N[6].fetch_add(1, Relaxed),
                        },
                        None => 0,
                    };
                    1
                }
            };
            stage::quiet_collect();
            let mut which = 3;
            let mut kept: (std::sync::Arc<[u32]>, u32) = (std::sync::Arc::from([]), 0);
            let placed = SHARED_MINE.with(|m| {
                let mut m = m.borrow_mut();
                let out = &mut m.1;
                out.clear();
                let at = words_of(heap0, table, Described::Persistent(i as u32), None, Some(live), out)? as usize;
                let head = out.get(at..at + HEAD)?;
                if head[6] != 0 {
                    return None;
                }
                let (len, bytes) = (head[4].max(1) as usize, head[5]);
                which = 4;
                let words = out.get(at + HEAD..at + HEAD + len)?;
                let placed = spare(heap, host, words, bytes, version)?;
                kept = (words.into(), bytes);
                Some(placed)
            });
            let objects = stage::quiet_collected();
            SHARED_N[if placed.is_some() { 2 } else { which }].fetch_add(1, Relaxed);
            let s = Shared { under, used, placed, tries, objects: objects.into(), noted: (0, 0), words: kept.0, bytes: kept.1, built: frame };
            all[i][v] = Some(s.clone());
            s
        }
    };
    drop(all);
    let placed = s.now(list);
    if s.settled() {
        SHARED_MINE.with(|m| {
            let mine = &mut m.borrow_mut().0;
            if mine.len() <= i {
                mine.resize_with(i + 1, || std::array::from_fn(|_| None));
            }
            mine[i][v] = Some(s);
        });
    }
    placed
}

/// Lists placed in spare dwords ([`spare`]), and those there was no room for.
static PLACED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// What stages' binds did with [`native`] on: read every table through the frame's words; else why not, by the
/// first table that kept them from it (unused, unused, bytes the program takes as a slot, what the program
/// reads beside or past the table, a table nothing described, no room or no list, tables in two versions, no
/// version this frame or no view table).
pub(crate) static STAGES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// A stage's bind counted in [`STAGES`], and the counts told at every 2^20th.
/// In [`HOT`]: a persistent table's words found as the thread saw them last.
const HOT_SHARED: usize = 9;

thread_local! {
    /// This thread's counts not yet added to [`STAGES`] (0 to 8) and `SHARED_N[0]` (9), and how many they are:
    /// the counts every bind moves are added 1,024 at a time (each alone crossed the cores at every bind).
    static HOT: std::cell::Cell<([u32; 10], u32)> = const { std::cell::Cell::new(([0; 10], 0)) };
}

/// One more of count `which` of [`HOT`]; true when the thread's counts were added to the shared ones.
fn hot(which: usize) -> bool {
    HOT.with(|h| {
        let (mut n, mut all) = h.get();
        n[which] += 1;
        all += 1;
        let full = all >= 1024;
        if full {
            for (k, c) in n.iter_mut().enumerate() {
                if *c != 0 {
                    if k < 9 { &STAGES[k] } else { &SHARED_N[0] }.fetch_add(u64::from(*c), Relaxed);
                    *c = 0;
                }
            }
            all = 0;
        }
        h.set((n, all));
        full
    })
}

/// `LARP_NATIVE_COUNTS=1`: the stages sent to the walk for bytes a program takes as a slot, by where: a table the
/// fill wrote in place, a persistent table's words, a list built at the bind.
pub(crate) static TAKEN_AT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Stages the native path refused for their translator's layout: no `t<SLOT_TABLES>`, flat tables, promoted
/// constant views, words read unpacked (`native_lists`' first test).
pub(crate) static REFUSED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn stage_bound(which: usize) {
    static ALL: AtomicU64 = AtomicU64::new(0);
    if !hot(which) {
        return;
    }
    if (ALL.fetch_add(1, Relaxed) + 1).is_multiple_of(1 << 10) {
        let n: Vec<u64> = STAGES.iter().map(|c| c.load(Relaxed)).collect();
        let d: Vec<u64> = AGES.iter().map(|c| c.load(Relaxed)).collect();
        if native() == 2 {
            tracing::info!(
                "native tables (check): at frame {}: lists built by the walk: of transient tables {} (carried from the \
                 list before {}), of persistent tables {} (carried {})",
                crate::frame::current(),
                BUILDS[0].load(Relaxed) + BUILDS[2].load(Relaxed),
                BUILDS[2].load(Relaxed),
                BUILDS[1].load(Relaxed) + BUILDS[3].load(Relaxed),
                BUILDS[3].load(Relaxed),
            );
        }
        tracing::info!(
            "native tables: LARP_FLAT_MEMO copies answered by one made before {:?}; LARP_FED_PLACED_ONCE given a view / not {:?}; placed views in the fed heap with no word, by where the quick answer stops x4 + the copy (not own, object's, plain, none) {:?}; persistent entries with no word (counts on): bytes, framed, constants, slot, no constants; no answer by record (no tag, slot, constant, placed, mip); unordered the same; -; placed: not bare, fed heap, no copy, no object, lock open, none open {:?}; probes (counts on): flat copies first / repeating with the same words / with other words, by dwords <=16 <=64 <=256 more, -, lists stood by why (port off, persistent, not made, owed, counts moved, part, list, live, heap, writes, found, port entries) {:?}; promoted constant views refused, by why (counts on): a plain view's slot / made once but too few bytes {:?}; bytes taken as a slot by where (counts on): in place {:?}; stages refused for the layout: {} (with no t252 {}, flat tables {}, promoted constant views {}, \
             words unpacked {}); flat tables bound natively: copied {}, read where placed {} (check: words compared {}, \
             other than the walk's {})",
            FLAT_MEMO.each_ref().map(|c| c.load(Relaxed)), FED_PLACED.each_ref().map(|c| c.load(Relaxed)), PROBE4.each_ref().map(|c| c.load(Relaxed)), PROBE3.each_ref().map(|c| c.load(Relaxed)), PROBE2.each_ref().map(|c| c.load(Relaxed)), PROMO_WHY.each_ref().map(|c| c.load(Relaxed)), TAKEN_AT.each_ref().map(|c| c.load(Relaxed)), n[1], REFUSED[0].load(Relaxed), REFUSED[1].load(Relaxed), REFUSED[2].load(Relaxed), REFUSED[3].load(Relaxed),
            FLAT[0].load(Relaxed), FLAT[3].load(Relaxed), FLAT[1].load(Relaxed), FLAT[2].load(Relaxed),
        );
        let f: Vec<u64> = FLAT_SIZES.iter().map(|c| c.load(Relaxed)).collect();
        tracing::info!(
            "flat tables (check) by where and size: in place {:?} ({} words), persistent {:?} ({} words), spare {:?} \
             ({} words); copy other than the card's {}; other than the walk's: in place {}, persistent {}, spare {} \
             (of them the card's as the walk's {})",
            &f[0..5], f[15], &f[5..10], f[16], &f[10..15], f[17], f[18], f[19], f[20], f[21], f[22],
        );
        tracing::info!(
            "native tables: stages that read every table through the frame's words {}; not: bytes taken as a slot {}, \
             reads beside or past the table {}, a table nothing described {}, no room or no list {}, tables in two \
             versions {}, no version or no view table {}. Lists placed in spare dwords {} (no room {}); frames with \
             no version free {}. Words compared {}, other than the list's {} in transient tables and {} in \
             persistent ones. Fills by frames since the place was last written (check mode): never {}, same frame \
             {}, 1 {}, 2 {}, 3 {}, 4 to 7 {}, 8 or more {}. Constant views outside the fed heap asked once: \
             answered by a view kept {}, made {}; not: bytes flights write {}, not the card's own copy {}, a write \
             lock open {}, off 256 bytes {}, no room {}, no slot {}; views of bytes off 16 bytes of the fed heap: \
             kept {}, made {}, not made {}; placed buffer views of a buffer object's copy: kept {}, made {}, not \
             made {}. Persistent tables' words asked at a bind: standing as the thread saw them {}, as another \
             thread made them {}; made and placed {}, made with an entry not plain {}, no room {}; made again for: \
             the title wrote into the table {}, a staged view that answers no more {}, another heap {}, uses under \
             an open write lock noted in a list {}, an entry not plain before {}",
            n[0], n[3], n[4], n[5], n[6], n[7], n[8],
            PLACED[0].load(Relaxed), PLACED[1].load(Relaxed), TURNS_REFUSED.load(Relaxed),
            COMPARED[0].load(Relaxed), COMPARED[1].load(Relaxed), COMPARED[2].load(Relaxed),
            d[0], d[1], d[2], d[3], d[4], d[5], d[6],
            ONCE_N[0].load(Relaxed), ONCE_N[1].load(Relaxed), ONCE_N[2].load(Relaxed), ONCE_N[3].load(Relaxed),
            ONCE_N[4].load(Relaxed), ONCE_N[5].load(Relaxed), ONCE_N[6].load(Relaxed), ONCE_N[7].load(Relaxed),
            ONCE_N[8].load(Relaxed), ONCE_N[9].load(Relaxed), ONCE_N[10].load(Relaxed),
            ONCE_N[11].load(Relaxed), ONCE_N[12].load(Relaxed), ONCE_N[13].load(Relaxed),
            SHARED_N[0].load(Relaxed), SHARED_N[1].load(Relaxed), SHARED_N[2].load(Relaxed), SHARED_N[3].load(Relaxed),
            SHARED_N[4].load(Relaxed),
            SHARED_WHY[0].load(Relaxed), SHARED_WHY[1].load(Relaxed), SHARED_WHY[2].load(Relaxed), SHARED_WHY[3].load(Relaxed),
            SHARED_WHY[4].load(Relaxed),
        );
        let t = taken_counts();
        tracing::info!(
            "native tables, entries by place a program takes as a slot: found at a bind {} (it went the general path), \
             entries of layouts learnt {}, entries given a view at a fill {}; tables read as they are by a program \
             that moves halves through entries with no unsigned twin {}, lists built at the bind placed with a view \
             made once for an entry by place {}; stages not read natively for: a view picked by a root constant {}, \
             halves moved through an entry that has an unsigned twin {}, a half past the list's most {}, a \
             persistent table read past its end {}, a list built at the bind read past its end {}, a list built at \
             the bind with an entry by place taken as a slot {}; persistent tables' words copied from those made for \
             an earlier frame {}, made again as those were 2 frames old {}",
            t[0], t[1], t[2], PAST[0].load(Relaxed), PAST[1].load(Relaxed),
            BESIDE[0].load(Relaxed), BESIDE[1].load(Relaxed), BESIDE[2].load(Relaxed), BESIDE[3].load(Relaxed),
            BESIDE[4].load(Relaxed), BESIDE[5].load(Relaxed), SHARED_N[5].load(Relaxed), SHARED_N[6].load(Relaxed),
        );
    }
}

/// Why stages were not read natively as reading beside or past a table, by the first table that said so.
pub(crate) static BESIDE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Binds whose program reads past the table's end: the slots after it were written in the stage's version of
/// the words (read in place); not.
pub(crate) static PAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Check mode: words compared and found other than the list's (in a transient table, in a persistent one).
static COMPARED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Check mode: the word a stage would have read in place (`theirs`) for slot `k` of the table at root parameter
/// `slot` (bit 31 of `k`: a persistent table; all ones: the stage had no list for the table), against the word
/// of the list the bind built (`word`). The first 48 that differ are told.
pub(crate) fn compared(slot: u8, compute: bool, k: u32, word: u32, theirs: u32) {
    COMPARED[0].fetch_add(1, Relaxed);
    if word == theirs && k != u32::MAX {
        return;
    }
    let persistent = k != u32::MAX && k >> 31 != 0;
    if COMPARED[1 + usize::from(persistent)].fetch_add(1, Relaxed) < 24 {
        tracing::warn!(
            slot,
            compute,
            persistent,
            entry = k & 0x7FFF_FFFF,
            list = format_args!("{word:#x}"),
            in_place = format_args!("{theirs:#x}"),
            frame = crate::frame::current(),
            "native tables (check): a word in place is not the list's"
        );
    }
}

/// Check mode: fills written in place, by the frames since the table's first slot was last written.
static AGES: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Check mode: the frame (plus one) each of the heap's slots was last the first of a table written in place.
fn aged(first: u32, slots: u32) {
    static LAST: OnceLock<Box<[AtomicU32]>> = OnceLock::new();
    let last = LAST.get_or_init(|| (0..slots).map(|_| AtomicU32::new(0)).collect());
    let Some(at) = last.get(first as usize) else { return };
    let now = crate::frame::current() as u32 + 1;
    let which = match at.swap(now, Relaxed) {
        0 => 0,
        before => match now.wrapping_sub(before) {
            0 => 1,
            1 => 2,
            2 => 3,
            3 => 4,
            4..=7 => 5,
            _ => 6,
        },
    };
    AGES[which].fetch_add(1, Relaxed);
}

thread_local! {
    static ENTRIES: RefCell<(Vec<u32>, Vec<u32>, Vec<u32>)> = const { RefCell::new((Vec::new(), Vec::new(), Vec::new())) };
    /// `LARP_SLOT_MEMO` (`stage::slot_memo`): the binding block's slots of the fill's entries, and by class and
    /// slot the record last found there with the slot it named and [`stage::moved`] (plus one; 0: none) then.
    static SLOTS: RefCell<(Vec<u16>, Vec<SlotMemo>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

#[derive(Clone, Copy, Default)]
struct SlotMemo {
    record: [u64; 4],
    moved: u64,
    word: u32,
}

/// `LARP_SLOT_MEMO=check`: entries asked of the memo, found there, found there with another word than the entry's;
/// then [`stage::moved`] and the frame at the last line, for the changes a frame.
static MEMO_N: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// The words of the table at `table`, filled just now as `layout` lays it out and read with view heap `heap0`
/// (the list's, 0 none), appended to `out`: [`HEAD`], a word for each slot of the table, the slots that name
/// bytes by their place, then the entries left to the bind's walk (those not plain: their places in the
/// layout's order, ascending; their words are the null slot here). Where they begin in `out`; none, and nothing
/// appended, with no view heap to read them with. The caller's notes are live in the order of lists (a kept
/// view is read with no lock).
pub(crate) fn fill(heap0: u64, table: u64, layout: u64, scope: u64, out: &mut Vec<u32>) -> Option<u32> {
    let version = if native() != 0 { version() } else { None };
    let mode = fill_keep();
    if mode == 0 || native() == 2 || scope == 0 {
        return words_of(heap0, table, Described::Transient(layout), Some(version), None, out);
    }
    fill_kept(heap0, table, layout, scope, version, mode, out)
}

/// `LARP_FILL_KEEP` (off by default; `1` on, `check` both ways compared, `count` counted only): a fill that
/// repeats the thread's last fill of the same layout in the same list (the same records at every entry, with
/// nothing the words depend on moved since) takes that fill's words: its records are compared, 32 bytes an
/// entry, where [`words_of`] looks each entry's view up (some 100,000 lookups a frame on the title's threads).
/// What the words stand under: the list's place in the order of lists (`scope`: while it is live what a look-up
/// gave it stands), the view heap, the version of the heap's words, the frame, the count of staged views that
/// moved (`stage::moved`), the count of write locks opened on buffer objects (an entry of an object's copy is
/// plain only while none is open on it) and the count of entries learnt as taken for a slot ([`take`]).
fn fill_keep() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("LARP_FILL_KEEP").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("check") => 2,
            Ok("count") => 3,
            _ => 0,
        };
        if mode != 0 {
            tracing::info!(mode, "table fills: a fill that repeats the thread's last of its layout in the same list takes its words (LARP_FILL_KEEP; 1 on, 2 checked against the words made anew, 3 counted only)");
        }
        mode
    })
}

/// A thread's last fill of a layout ([`fill_keep`]).
#[derive(Default)]
struct KeptFill {
    layout: u64,
    heap0: u64,
    scope: u64,
    version: Option<usize>,
    /// `stage::moved`, `bufobj::opened`, [`TAKEN_CHANGES`], the frame: read before the fill's look-ups.
    under: [u64; 4],
    entries: Vec<u32>,
    records: Vec<[u64; 4]>,
    /// The fill's words as [`words_of`] appended them: [`HEAD`], a word a slot, the entries by place, the
    /// entries left to the walk.
    note: Vec<u32>,
}

/// A thread's kept fills: placed by a hash of the layout and of the records at its entries (run fk1: only one
/// fill in twenty repeats the thread's *last* fill of its layout; the title goes back and forth between sets).
const KEPT_FILLS: usize = 512;

/// Counts of [`fill_kept`]: fills, repeats, then fills made anew for: another layout in the place, another list,
/// another heap or version, a count that moved (staged views, lock openings, entries taken, the frame: one
/// each), another layout's entries, another record, a table not whole in the heap; repeats whose words made
/// anew differed (`check`).
static KEPT_N: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

thread_local! {
    static KEPT: RefCell<(Vec<KeptFill>, Vec<u32>, Vec<u32>, [u64; 13], Vec<[u64; 4]>)> = RefCell::new((Vec::new(), Vec::new(), Vec::new(), [0; 13], Vec::new()));
}

fn fill_kept(heap0: u64, table: u64, layout: u64, scope: u64, version: Option<usize>, mode: u8, out: &mut Vec<u32>) -> Option<u32> {
    // Read before any look-up of this fill: a count that moves while it is made leaves it unrepeated.
    let under = [stage::moved(), crate::bufobj::opened(), TAKEN_CHANGES.load(Acquire), crate::frame::current()];
    KEPT.with_borrow_mut(|(fills, entries, checked, n, records)| {
        if fills.is_empty() {
            fills.resize_with(KEPT_FILLS, KeptFill::default);
        }
        n[0] += 1;
        if n[0].is_multiple_of(1 << 12) {
            for (all, mine) in KEPT_N.iter().zip(n.iter_mut()) {
                all.fetch_add(std::mem::take(mine), Relaxed);
            }
            if KEPT_N[0].load(Relaxed).is_multiple_of(1 << 19) {
                let v = KEPT_N.each_ref().map(|c| c.load(Relaxed));
                tracing::info!(
                    "table fills kept (LARP_FILL_KEEP), since the start at frame {}: {} fills, {} repeats of the thread's last of the layout; made anew for: another layout or set in its place {}, another list {}, another heap or version {}, staged views moved {}, a write lock opened {}, an entry learnt as taken {}, another frame {}, the layout's entries changed {}, another record {}, the table not whole in the heap {}; repeats whose words made anew differed (check) {}",
                    crate::frame::current(), v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11], v[12]
                );
            }
        }
        // What a repeat needs of the heap, as `words_of` asks it.
        let heap = (heap0 != 0).then(|| crate::descriptor::heap(heap0 as crate::object::This));
        let host = heap.and_then(|h| h.host()).filter(|host| stage::region_in(&host.heap));
        let first = heap.and_then(|h| h.index(table));
        // The layout's entries and the records at them, as the title has just filled them, and their place
        // among the kept fills.
        entries.clear();
        records.clear();
        let count = tablefill::entries(Described::Transient(layout), entries);
        let in_heap = heap.map_or(0, |h| u32::try_from(h.end().saturating_sub(table).div_ceil(32)).unwrap_or(u32::MAX));
        let whole = count.is_some_and(|c| c.max(1) <= in_heap);
        let mut place = layout.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if whole {
            for &e in entries.iter() {
                // SAFETY: an entry of the table in the view heap, 32 bytes, which its thread has just filled.
                let r = unsafe { ((table + u64::from(e & tablefill::INDEX) * 32) as *const [u64; 4]).read_unaligned() };
                for w in r {
                    place = (place ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
                }
                records.push(r);
            }
        }
        let kept = &mut fills[(place >> 40) as usize % KEPT_FILLS];
        let why = if kept.layout != layout {
            2
        } else if kept.scope != scope {
            3
        } else if kept.heap0 != heap0 || kept.version != version {
            4
        } else if let Some(k) = (0..4).find(|&k| kept.under[k] != under[k]) {
            5 + k
        } else {
            0
        };
        let mut repeat = None;
        if why == 0
            && let (Some(heap), Some(host), Some(first)) = (heap, host, first)
        {
            if count != Some(kept.note[4]) || *entries != kept.entries {
                n[9] += 1;
            } else if !whole {
                n[11] += 1;
            } else if *records != kept.records {
                n[10] += 1;
            } else {
                repeat = Some((heap, host, first));
            }
        } else if why != 0 {
            n[why] += 1;
        }
        if let Some((heap, host, first)) = repeat {
            n[1] += 1;
            if mode == 1 || mode == 2 {
                let at = out.len();
                out.extend_from_slice(&kept.note);
                out[at] = table as u32;
                out[at + 1] = (table >> 32) as u32;
                out[at + 8] = 0;
                let len = kept.note[4].max(1);
                if kept.note[6] == 0
                    && let Some(version) = version
                    && let Some((words, _, title)) = host.words(version, heap.count())
                    && first.checked_add(len).is_some_and(|end| end <= title)
                {
                    // SAFETY: as in `words_of`: `len` dwords from the table's first slot, all slots of the heap.
                    unsafe { std::ptr::copy_nonoverlapping(out.as_ptr().add(at + HEAD), words.add(first as usize), len as usize) };
                    mirrored(host, version, first as usize, out.as_ptr().wrapping_add(at + HEAD), len as usize);
                    out[at + 8] = version as u32 + 1;
                }
                if mode == 2 {
                    // Made anew beside, compared, and the words made anew kept.
                    checked.clear();
                    let made = words_of(heap0, table, Described::Transient(layout), Some(Some(version).flatten()), None, checked);
                    if made.is_none() || checked[..] != out[at..] {
                        n[12] += 1;
                        static SAID: AtomicU32 = AtomicU32::new(0);
                        if SAID.fetch_add(1, Relaxed) < 16 {
                            tracing::warn!("table fills kept (check): a repeat's words differ from those made anew: layout {layout:#x}, table {table:#x}, kept {:x?}, anew {:x?}", &out[at..], &checked[..]);
                        }
                        out.truncate(at);
                        made?;
                        out.extend_from_slice(checked);
                    }
                    return u32::try_from(at).ok();
                }
                return u32::try_from(at).ok();
            }
        }
        let at = words_of(heap0, table, Described::Transient(layout), Some(version), None, out)? as usize;
        // Kept for the next fill of the layout: with the records as they are now (the thread's own, just filled).
        kept.layout = 0;
        if whole && count == Some(out[at + 4]) {
            std::mem::swap(&mut kept.records, records);
            std::mem::swap(&mut kept.entries, entries);
            kept.note.clear();
            kept.note.extend_from_slice(&out[at..]);
            (kept.layout, kept.heap0, kept.scope, kept.version, kept.under) = (layout, heap0, scope, version, under);
        }
        u32::try_from(at).ok()
    })
}

/// [`fill`] for the table `described` describes. `place`: a table filled just now, whose words are also
/// written at its own place in that version of the heap's words where every entry is plain.
fn words_of(heap0: u64, table: u64, described: Described, place: Option<Option<usize>>, live: Option<&stage::Live>, out: &mut Vec<u32>) -> Option<u32> {
    if heap0 == 0 {
        return None;
    }
    let heap = crate::descriptor::heap(heap0 as crate::object::This);
    let host = heap.host()?;
    if !stage::region_in(&host.heap) || heap.index(table).is_none() {
        return None;
    }
    // The entries with a record: those in the heap (`crate::draw`'s `entries_in`).
    let in_heap = u32::try_from(heap.end().saturating_sub(table).div_ceil(32)).unwrap_or(u32::MAX);
    let null = host.title_null();
    let shared = matches!(described, Described::Persistent(_));
    // The entries of tables of this layout that some stage's program took as a slot alone ([`taken`]): asked
    // at the table's first entry that names bytes by their place.
    let mut as_slots: Option<Option<std::sync::Arc<Taken>>> = None;
    let mut as_slot = |k: u32| match described {
        Described::Transient(layout) if native() != 0 => as_slots.get_or_insert_with(|| taken(layout)).as_ref().is_some_and(|t| t.has(k)),
        _ => false,
    };
    ENTRIES.with(|kept| {
        let mut kept = kept.borrow_mut();
        let (entries, bytes, slow) = &mut *kept;
        entries.clear();
        bytes.clear();
        slow.clear();
        // `LARP_SLOT_MEMO`: a transient table's records by the block's slot they were gathered from.
        let memo_mode = if matches!(described, Described::Transient(_)) && !stage::stay_short() { stage::slot_memo() } else { 0 };
        let mut slots_kept = if memo_mode != 0 { SLOTS.with(|s| s.try_borrow_mut().ok().map(|mut s| std::mem::take(&mut *s))) } else { None };
        let count = match slots_kept.as_mut() {
            Some((slots, memo)) => {
                slots.clear();
                if memo.is_empty() {
                    memo.resize(3 << 11, SlotMemo::default());
                }
                if stage::memo_by_record() { tablefill::entries(described, entries) } else { tablefill::entries_slots(described, entries, Some(slots)) }
            }
            None => tablefill::entries(described, entries),
        };
        let Some(count) = count else {
            if let Some(kept) = slots_kept {
                SLOTS.with(|s| *s.borrow_mut() = kept);
            }
            return None;
        };
        let moved = if slots_kept.is_some() { stage::moved() + 1 } else { 0 };
        let at = out.len();
        out.extend_from_slice(&[table as u32, (table >> 32) as u32, heap0 as u32, (heap0 >> 32) as u32, count, 0, 0, entries.len() as u32, 0]);
        out.resize(at + HEAD + count.max(1) as usize, null);
        // `LARP_PREFETCH=1`: the entries' keys asked for at once, before the loop reads them one by one.
        if stage::prefetch_on() {
            for &e in entries.iter() {
                let k = e & tablefill::INDEX;
                if k < in_heap {
                    // SAFETY: an entry of the table in the view heap, 32 bytes, which its thread has just filled.
                    stage::prefetch(&unsafe { ((table + u64::from(k) * 32) as *const [u64; 4]).read_unaligned() });
                }
            }
        }
        for (i, &e) in entries.iter().enumerate() {
            let k = e & tablefill::INDEX;
            let word = if k >= in_heap {
                Some(null)
            } else {
                // SAFETY: an entry of the table in the view heap, 32 bytes, which its thread has just filled.
                let r = unsafe { ((table + u64::from(k) * 32) as *const [u64; 4]).read_unaligned() };
                let unordered = e >> tablefill::CLASS_SHIFT & 3 == tablefill::UAV;
                // `LARP_SLOT_MEMO`: the record the thread last found at this slot of the block, found again.
                let memo_at = if stage::memo_by_record() {
                    // (By the record's own bytes: 6,144 places.)
                    slots_kept.as_ref().map(|_| {
                        let h = (r[0] ^ r[1].rotate_left(17) ^ r[2].rotate_left(31) ^ r[3].rotate_left(47)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                        (((h >> 32) * (3 << 11)) >> 32) as usize
                    })
                } else {
                    slots_kept.as_ref().and_then(|(slots, _)| slots.get(i)).map(|&slot| ((e >> tablefill::CLASS_SHIFT & 3) as usize) << 11 | usize::from(slot))
                };
                let mut remembered = None;
                if let (Some(m), Some((_, memo))) = (memo_at, slots_kept.as_ref())
                    && let Some(m) = memo.get(m)
                    && m.moved == moved
                    && m.record == r
                {
                    if memo_mode == 1 {
                        out[at + HEAD + k as usize] = m.word;
                        continue;
                    }
                    remembered = Some(m.word);
                }
                if memo_mode != 0 {
                    stage::quick_dynamic();
                }
                // (A persistent table's entry whose view is not staged yet: staged now, once for every list.)
                let mut answer = stage::fast(&r, true, unordered);
                if let (Some(m), Some((_, memo))) = (memo_at, slots_kept.as_mut()) {
                    let plain = !stage::quick_dynamic();
                    if memo_mode == 2 {
                        let n = MEMO_N[0].fetch_add(1, Relaxed) + 1;
                        if let Some(word) = remembered {
                            MEMO_N[1].fetch_add(1, Relaxed);
                            if !matches!(answer, Some(stage::Fast::Slot(index, texture)) if slot_word(index, texture, host) == word && plain) && MEMO_N[2].fetch_add(1, Relaxed) < 16 {
                                tracing::error!(word, plain, slot = m & 0x7FF, class = m >> 11, "LARP_SLOT_MEMO=check: the memo's word is not the entry's");
                            }
                        }
                        if n.is_multiple_of(1 << 22) {
                            let (now, frame) = (stage::moved(), crate::frame::current());
                            let (was, then) = (MEMO_N[3].swap(now, Relaxed), MEMO_N[4].swap(frame, Relaxed));
                            tracing::info!(
                                "bandaid slot memo (LARP_SLOT_MEMO=check): {} entries of transient tables asked, {} found in the memo ({:.1}%), {} of them with another word than the entry's; entry keys changed {:.2} times a frame since the last line",
                                n,
                                MEMO_N[1].load(Relaxed),
                                MEMO_N[1].load(Relaxed) as f64 * 100.0 / n as f64,
                                MEMO_N[2].load(Relaxed),
                                (now - was) as f64 / (frame - then).max(1) as f64
                            );
                        }
                    }
                    if let Some(kept) = memo.get_mut(m) {
                        *kept = match answer {
                            Some(stage::Fast::Slot(index, texture)) if plain => SlotMemo { record: r, moved, word: slot_word(index, texture, host) },
                            _ => SlotMemo::default(),
                        };
                    }
                }
                let mut gone = None;
                if answer.is_none()
                    && let Some(live) = live
                {
                    gone = match stage::stage_now(&r, live) {
                        stage::Now::Null => Some(null),
                        stage::Now::Refused(view) => null_once(host, &view),
                        stage::Now::Constants(a, size) if a == 0 || size == 0 => host.null_raw(),
                        stage::Now::Constants(a, size) if crate::heapfeed::holds(a, u64::from(size)) => host
                            .heap_view(a, size)
                            .filter(|_| crate::heapfeed::made_holding(a, u64::from(size)))
                            .map(|units| larp_shader::emit::CONSTANTS_IN_HEAP | units),
                        stage::Now::Constants(a, size) => constants_once(host, a, size),
                        stage::Now::Staged | stage::Now::Other => None,
                    };
                    answer = stage::fast(&r, true, unordered);
                }
                match answer {
                    None if gone.is_some() => gone,
                    // A persistent table's words are read by every list of the frame, whatever its program
                    // takes: bytes by a view made once (not by their place, which some programs do not take),
                    // per-frame memory by a view made once (not the calling thread's own).
                    Some(stage::Fast::Bytes(a, len)) if shared => bytes_once(host, &r, a, len),
                    Some(stage::Fast::Framed(_)) if shared => framed_once(host, &r),
                    // (An entry a program takes as a slot alone: a view, which every program reads.)
                    Some(stage::Fast::Bytes(a, len)) if as_slot(k) => {
                        TAKEN_N[2].fetch_add(1, Relaxed);
                        bytes_once(host, &r, a, len)
                    }
                    Some(stage::Fast::Bytes(a, len)) => match host.heap_view(a, len).filter(|_| crate::heapfeed::made_holding(a, u64::from(len))) {
                        Some(units) => {
                            bytes.push(k);
                            Some(larp_shader::emit::BYTES_IN_HEAP | units)
                        }
                        None => bytes_once(host, &r, a, len),
                    },
                    Some(stage::Fast::Slot(index, texture)) => Some(slot_word(index, texture, host)),
                    Some(stage::Fast::Framed(index)) => Some(slot_word(index, false, host)),
                    Some(stage::Fast::Constants(a, size)) => {
                        if crate::heapfeed::holds(a, u64::from(size)) {
                            host.heap_view(a, size)
                                .filter(|_| crate::heapfeed::made_holding(a, u64::from(size)))
                                .map(|units| larp_shader::emit::CONSTANTS_IN_HEAP | units)
                        } else {
                            constants_once(host, a, size)
                        }
                    }
                    Some(stage::Fast::NoConstants) => host.null_raw(),
                    None if unordered => None,
                    None => placed_once(host, &r),
                }
            };
            match word {
                Some(word) => out[at + HEAD + k as usize] = word,
                None => {
                    // A probe with the counts on: a persistent table's entry with no word, by why.
                    if shared && k < in_heap && counts_on() {
                        // SAFETY: an entry of the table in the heap, 32 bytes.
                        let r = unsafe { ((table + u64::from(k) * 32) as *const [u64; 4]).read_unaligned() };
                        let unordered = e >> tablefill::CLASS_SHIFT & 3 == tablefill::UAV;
                        let why = match stage::fast(&r, true, unordered) {
                            Some(stage::Fast::Bytes(..)) => 0,
                            Some(stage::Fast::Framed(_)) => 1,
                            Some(stage::Fast::Constants(..)) => 2,
                            Some(stage::Fast::Slot(..)) => 3,
                            Some(stage::Fast::NoConstants) => 4,
                            None => {
                                let kind = stage::slow_record_kind(&r);
                                if kind == 3 && !unordered {
                                    // A placed record: where `placed_once` stops.
                                    match stage::placed_buffer_bare(&r) {
                                        None => 16,
                                        Some((_, from, to)) => {
                                            let len = to.saturating_sub(from);
                                            if crate::heapfeed::holds(from, len) {
                                                let w = stage::slow_placed_why(&r);
                                                let sub = match crate::shadow::find(from, len) {
                                                    None => 3,
                                                    Some(sh) if !sh.only_held() => 0,
                                                    Some(sh) if sh.uploaded() => 1,
                                                    Some(_) => 2,
                                                };
                                                if PROBE4[w * 4 + sub].fetch_add(1, Relaxed) < 6 {
                                                    tracing::info!("probe: a persistent table's placed view in the fed heap with no word: table {table:#x} entry {k} from {from:#x} len {len:#x} fed made {}: {}", crate::heapfeed::made_holding(from, len), stage::slow_placed_say(&r));
                                                }
                                                17
                                            } else {
                                                match crate::shadow::find(from, len) {
                                                    None => 18,
                                                    Some(sh) => match sh.object_lock_open() { None => 19, Some(true) => 20, Some(false) => 21 },
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    5 + usize::from(unordered) * 5 + kind
                                }
                            }
                        };
                        PROBE3[why].fetch_add(1, Relaxed);
                    }
                    slow.push(i as u32)
                }
            }
        }
        if let Some(kept) = slots_kept {
            SLOTS.with(|s| *s.borrow_mut() = kept);
        }
        out[at + 5] = bytes.len() as u32;
        out[at + 6] = slow.len() as u32;
        // Every entry plain: the words written where the card reads them, at the table's own place in this
        // frame's version of the heap's words (`native`), by the thread that filled it: the title fills a
        // table whole and binds it in the list it filled it in.
        let len = count.max(1);
        if let Some(Some(version)) = place
            && slow.is_empty()
            && len <= in_heap
            && let Some(first) = heap.index(table)
            && let Some((words, _, title)) = host.words(version, heap.count())
            && first.checked_add(len).is_some_and(|end| end <= title)
        {
            // SAFETY: `len` dwords from the table's first slot, all slots of the heap (`len <= in_heap`), in
            // the mapping of a dword a slot; the title's threads fill tables that do not overlap.
            unsafe { std::ptr::copy_nonoverlapping(out.as_ptr().add(at + HEAD), words.add(first as usize), len as usize) };
            mirrored(host, version, first as usize, out.as_ptr().wrapping_add(at + HEAD), len as usize);
            out[at + 8] = version as u32 + 1;

            if native() == 2 {
                aged(first, title);
            }
        }
        out.extend_from_slice(bytes);
        out.extend_from_slice(slow);
        u32::try_from(at).ok()
    })
}

/// The entries of a table layout that the program of some stage took as a view's slot alone
/// (`crate::pipeline::host::TablePlan::slot_bits`): at a fill of that layout their words are views' slots, not
/// their bytes' place, so the stage reads the table where the fill wrote it.
#[derive(Default, Clone)]
pub(crate) struct Taken {
    every: bool,
    bits: Vec<u64>,
}

impl Taken {
    fn has(&self, k: u32) -> bool {
        self.every || self.bits.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0)
    }
}

/// By layout ([`Taken`]), and how often it changed (the threads' copies are of one count).
static TAKEN: Mutex<Option<std::collections::HashMap<u64, std::sync::Arc<Taken>>>> = Mutex::new(None);
static TAKEN_CHANGES: AtomicU64 = AtomicU64::new(0);
/// Binds that found an entry by its place taken as a slot (they went the bind's general path); entries learnt;
/// entries a fill gave a view for it.
static TAKEN_N: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

thread_local! {
    /// This thread's copy of [`TAKEN`] and the count it is of.
    static TAKEN_MINE: RefCell<(u64, std::collections::HashMap<u64, std::sync::Arc<Taken>>)> = RefCell::new((u64::MAX, Default::default()));
}

/// [`Taken`] of `layout`, if a bind told any ([`take`]). `LARP_UNPACKED_NATIVE=1` (off by default; needs
/// `LARP_FLAT_NATIVE`): a program that takes the words' slots unpacked reads the frame's words where none of its
/// tables' words carries a packed shift.
pub(crate) fn unpacked_native() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| flat_native() != 0 && std::env::var("LARP_UNPACKED_NATIVE").is_ok_and(|v| v.trim() == "1"))
}

/// Probe: whether entry `k` of `layout` is learnt as taken as a slot.
/// (Counts on): promoted constant views refused at the bind: a plain view's slot, constants made
/// once with fewer bytes than the program reads.
pub(crate) static PROMO_WHY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// (Counts on), probes of the bind's native path: flat copies first for their place in the list /
/// repeating one with the same words / with other words [0..3]; copies by dwords (<=16, <=64, <=256, more) [3..7];
/// [7] unused; lists stood by the native path, by the first reason they did not stand (port off, persistent,
/// not made, owed, counts moved, part, list, live, heap, writes, found, port entries) [8..20].
/// `LARP_FLAT_MEMO` (counts on): flat copies answered by one made before in the list.
pub(crate) static FLAT_MEMO: [AtomicU64; 1] = [const { AtomicU64::new(0) }; 1];

/// `LARP_FLAT_MEMO=1`, off by default: a flat table's copy made once a list for the same dwords of the same
/// version (`crate::draw`'s native lists).
pub(crate) fn flat_memo() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_FLAT_MEMO").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("bandaid (LARP_FLAT_MEMO=1): a flat table's copy is made once a list for the same words of a version");
        }
        on
    })
}

/// `LARP_FED_PLACED_ONCE` (counts on): placed views of fed-heap bytes their record does not carry, given a view
/// made once; not given one.
pub(crate) static FED_PLACED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `LARP_FED_PLACED_ONCE=1`, off by default: [`placed_once`] answers a placed view of fed-heap bytes whose
/// record carries nothing.
pub(crate) fn fed_placed_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_FED_PLACED_ONCE").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("bandaid (LARP_FED_PLACED_ONCE=1): placed views of fed-heap bytes their record does not carry get a view made once");
        }
        on
    })
}

pub(crate) static PROBE2: [AtomicU64; 20] = [const { AtomicU64::new(0) }; 20];
/// (Counts on): a persistent table's entries that got no word, by why: bytes with no view made once,
/// per-frame memory with none, constants with none, a slot (a race), no constants [0..5]; no fast answer, by the
/// record (no tag, slot, constant, placed, mip) [5..10]; the same of the unordered kind [10..15]; [15] unused; a
/// placed record: not a bare buffer view, in the fed heap, no copy, a copy that is no object's, a write lock open,
/// none open (the view not made) [16..22].
pub(crate) static PROBE3: [AtomicU64; 22] = [const { AtomicU64::new(0) }; 22];
/// (Counts on): a persistent table's placed buffer view in the fed heap with no word: by where
/// `stage::quick_plain` stops (`stage::slow_placed_why`, 0..13) times 4, plus what its copy is (not the layer's
/// own, a buffer object's, plain, none found).
pub(crate) static PROBE4: [AtomicU64; 52] = [const { AtomicU64::new(0) }; 52];

pub(crate) fn is_taken(layout: u64, k: u32) -> bool {
    taken(layout).is_some_and(|t| t.has(k))
}

fn taken(layout: u64) -> Option<std::sync::Arc<Taken>> {
    let changes = TAKEN_CHANGES.load(Acquire);
    if changes == 0 {
        return None;
    }
    TAKEN_MINE.with_borrow_mut(|mine| {
        if mine.0 != changes {
            let all = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
            mine.1 = all.clone().unwrap_or_default();
            mine.0 = changes;
        }
        mine.1.get(&layout).cloned()
    })
}

/// A stage bound a table of `layout` whose entry `k` named bytes by their place while its program takes that
/// entry as a slot alone (`every`: every entry): fills of the layout write views there from now on.
pub(crate) fn take(layout: u64, every: bool, k: u32) {
    TAKEN_N[0].fetch_add(1, Relaxed);
    let mut all = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_with(Default::default);
    let before = all.get(&layout).map(|t| (**t).clone()).unwrap_or_default();
    if before.has(k) && (before.every || !every) {
        return;
    }
    let mut now = before;
    now.every |= every;
    let word = k as usize / 64;
    if now.bits.len() <= word {
        now.bits.resize(word + 1, 0);
    }
    now.bits[word] |= 1 << (k % 64);
    all.insert(layout, std::sync::Arc::new(now));
    TAKEN_N[1].fetch_add(1, Relaxed);
    TAKEN_CHANGES.fetch_add(1, Release);
}

/// For the report: [`TAKEN_N`].
pub(crate) fn taken_counts() -> [u64; 3] {
    TAKEN_N.each_ref().map(|n| n.load(Relaxed))
}

/// What [`Gather::decode`] says of the word it gave an entry: none (the entry is left to the bind's walk); one
/// that stands for this fill alone (a view made once, a per-frame view, a buffer object's copy, an unordered
/// view); a plain view's slot, which stands while [`stage::moved`] is what it was before the decode and the
/// staging slots are not short; bytes named by their place in the fed heap, and constants there or none at all,
/// which stand while the record is the one decoded.
pub const GOT_SLOW: u8 = 0;
pub const GOT_ONCE: u8 = 1;
pub const GOT_PLAIN: u8 = 2;
pub const GOT_BYTES: u8 = 3;
pub const GOT_FIXED: u8 = 4;

thread_local! {
    /// Vectors of [`Gather`]s, kept between tables for their room (a flush has up to four tables in hand at once).
    static GATHER_SPARE: RefCell<Vec<Vec<u32>>> = const { RefCell::new(Vec::new()) };
    /// The thread's tables gathered and those written at their own place, not yet added to [`GATHERED`].
    static GATHERED_MINE: std::cell::Cell<[u64; 2]> = const { std::cell::Cell::new([0; 2]) };
}

/// Tables ended by a [`Gather`], and of them those written at their own place in the heap's words (added by
/// each thread at every 1,024 of its own).
static GATHERED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn gather_spare() -> Vec<u32> {
    let mut v = GATHER_SPARE.with(|s| s.borrow_mut().pop()).unwrap_or_default();
    v.clear();
    v
}

/// Remake (`LARP_REMAKE_WORDS`, `apps/larp`'s `remake.rs`): the words of a transient table taken entry by entry
/// while our own fill gathers it, in place of [`fill`] at the bind that follows: what [`words_of`] writes for a
/// table just filled (`Described::Transient`, with a place), from each record as the fill has it in hand
/// ([`Gather::decode`]) or from the word the fill's slot keeps for it ([`Gather::put`], [`Gather::put_bytes`]).
/// The entries are given in the layout's order, as [`tablefill::entries`] lists them (those past the table's
/// size left out). The caller's list is live since before the first decode.
pub struct Gather {
    out: Vec<u32>,
    bytes: Vec<u32>,
    slow: Vec<u32>,
    heap: &'static crate::descriptor::Heap,
    host: &'static crate::descriptor::host::HostHeap,
    table: u64,
    layout: u64,
    heap0: u64,
    null: u32,
    in_heap: u32,
    entries: u32,
    version: Option<usize>,
    taken: Option<Option<std::sync::Arc<Taken>>>,
}

impl Gather {
    /// For the table of `count` slots at `table`, read with view heap `heap0`; none where [`words_of`] gives
    /// none (no view heap, a table outside it) or the words are not read in place ([`native`] not on).
    pub(crate) fn begin(heap0: u64, table: u64, layout: u64, count: u32) -> Option<Gather> {
        if heap0 == 0 || layout == 0 || !on() || native() != 1 || fill_keep() != 0 || stage::slot_memo() != 0 {
            return None;
        }
        let heap: &'static crate::descriptor::Heap = crate::descriptor::heap(heap0 as crate::object::This);
        let host = heap.host()?;
        if !stage::region_in(&host.heap) || heap.index(table).is_none() {
            return None;
        }
        let in_heap = u32::try_from(heap.end().saturating_sub(table).div_ceil(32)).unwrap_or(u32::MAX);
        let null = host.title_null();
        let (mut out, bytes, slow) = (gather_spare(), gather_spare(), gather_spare());
        out.extend_from_slice(&[table as u32, (table >> 32) as u32, heap0 as u32, (heap0 >> 32) as u32, count, 0, 0, 0, 0]);
        out.resize(HEAD + count.max(1) as usize, null);
        Some(Gather { out, bytes, slow, heap, host, table, layout, heap0, null, in_heap, entries: 0, version: version(), taken: None })
    }

    /// The view heap the words are read with: a word kept stands for this heap alone.
    #[inline]
    pub fn heap0(&self) -> u64 {
        self.heap0
    }

    fn as_slot(&mut self, k: u32) -> bool {
        let layout = self.layout;
        self.taken.get_or_insert_with(|| taken(layout)).as_ref().is_some_and(|t| t.has(k))
    }

    /// The word of the entry at slot `k` of the table whose record is `r` (`unordered`: an entry of the
    /// unordered kind), as [`words_of`] finds it, and what it stands for (`GOT_*`). Nothing is written.
    pub fn resolve(&mut self, k: u32, r: &[u64; 4], unordered: bool) -> (Option<u32>, u8) {
        if k >= self.in_heap {
            return (Some(self.null), GOT_ONCE);
        }
        let host = self.host;
        stage::quick_dynamic();
        let found = stage::fast(r, true, unordered);
        let dynamic = stage::quick_dynamic();
        let by_place = |a: u64, len: u32| host.heap_view(a, len).filter(|_| crate::heapfeed::made_holding(a, u64::from(len)));
        match found {
            Some(stage::Fast::Bytes(a, len)) if self.as_slot(k) => {
                TAKEN_N[2].fetch_add(1, Relaxed);
                (bytes_once(host, r, a, len), GOT_ONCE)
            }
            Some(stage::Fast::Bytes(a, len)) => match by_place(a, len) {
                Some(units) => (Some(larp_shader::emit::BYTES_IN_HEAP | units), GOT_BYTES),
                None => (bytes_once(host, r, a, len), GOT_ONCE),
            },
            Some(stage::Fast::Slot(index, texture)) => (Some(slot_word(index, texture, host)), if dynamic { GOT_ONCE } else { GOT_PLAIN }),
            Some(stage::Fast::Framed(index)) => (Some(slot_word(index, false, host)), GOT_ONCE),
            Some(stage::Fast::Constants(a, size)) if crate::heapfeed::holds(a, u64::from(size)) => {
                (by_place(a, size).map(|units| larp_shader::emit::CONSTANTS_IN_HEAP | units), GOT_FIXED)
            }
            Some(stage::Fast::Constants(a, size)) => (constants_once(host, a, size), GOT_ONCE),
            Some(stage::Fast::NoConstants) => (host.null_raw(), GOT_FIXED),
            None if unordered => (None, GOT_SLOW),
            None => (placed_once(host, r), GOT_ONCE),
        }
    }

    /// The next entry of the layout, at slot `k`, by its record ([`Gather::resolve`]): its word and what it
    /// stands for.
    #[inline]
    pub fn decode(&mut self, k: u32, r: &[u64; 4], unordered: bool) -> (u32, u8) {
        let (word, got) = self.resolve(k, r, unordered);
        self.note(k, word, got)
    }

    #[inline]
    fn note(&mut self, k: u32, word: Option<u32>, got: u8) -> (u32, u8) {
        let i = self.entries;
        self.entries += 1;
        match word {
            Some(word) => {
                if got == GOT_BYTES {
                    self.bytes.push(k);
                }
                self.out[HEAD + k as usize] = word;
                (word, got)
            }
            None => {
                self.slow.push(i);
                (self.null, GOT_SLOW)
            }
        }
    }

    /// The next entry of the layout, at slot `k`, by a word kept for it from a decode that still stands
    /// (`GOT_PLAIN` or `GOT_FIXED`).
    #[inline]
    pub fn put(&mut self, k: u32, word: u32) {
        self.entries += 1;
        self.out[HEAD + k as usize] = if k >= self.in_heap { self.null } else { word };
    }

    /// The next entry of the layout, at slot `k`, by the word kept for bytes named by their place (`GOT_BYTES`),
    /// with the record it was decoded from: where the layout has learnt that a program takes the entry as a
    /// slot alone, the record is decoded again (a view made once of the bytes).
    #[inline]
    pub fn put_bytes(&mut self, k: u32, word: u32, r: &[u64; 4]) {
        if k >= self.in_heap || self.as_slot(k) {
            self.decode(k, r, false);
            return;
        }
        self.entries += 1;
        self.bytes.push(k);
        self.out[HEAD + k as usize] = word;
    }

    /// The table's words as [`fill`] leaves them (they begin with [`HEAD`]), written too at the table's own
    /// place in this frame's version of the heap's words where every entry has a word.
    pub(crate) fn end(mut self) -> Vec<u32> {
        let count = self.out[4];
        self.out[5] = self.bytes.len() as u32;
        self.out[6] = self.slow.len() as u32;
        self.out[7] = self.entries;
        let len = count.max(1);
        let mut placed = 0;
        if let Some(version) = self.version
            && self.slow.is_empty()
            && len <= self.in_heap
            && let Some(first) = self.heap.index(self.table)
            && let Some((words, _, title)) = self.host.words(version, self.heap.count())
            && first.checked_add(len).is_some_and(|end| end <= title)
        {
            // SAFETY: as in `words_of`: `len` dwords from the table's first slot, all slots of the heap; the
            // title's threads fill tables that do not overlap.
            unsafe { std::ptr::copy_nonoverlapping(self.out.as_ptr().add(HEAD), words.add(first as usize), len as usize) };
            mirrored(self.host, version, first as usize, self.out.as_ptr().wrapping_add(HEAD), len as usize);
            self.out[8] = version as u32 + 1;
            placed = 1;
        }
        let [n, m] = GATHERED_MINE.get();
        if (n + 1).is_multiple_of(1024) {
            GATHERED[0].fetch_add(n + 1, Relaxed);
            GATHERED[1].fetch_add(m + placed, Relaxed);
            GATHERED_MINE.set([0; 2]);
        } else {
            GATHERED_MINE.set([n + 1, m + placed]);
        }
        self.out.extend_from_slice(&self.bytes);
        self.out.extend_from_slice(&self.slow);
        std::mem::take(&mut self.out)
    }

    /// The vector [`Gather::end`] gave, back for the next table.
    pub(crate) fn done(out: Vec<u32>) {
        GATHER_SPARE.with(|s| s.borrow_mut().push(out));
    }
}

impl Drop for Gather {
    fn drop(&mut self) {
        let spare = [std::mem::take(&mut self.out), std::mem::take(&mut self.bytes), std::mem::take(&mut self.slow)];
        GATHER_SPARE.with(|s| {
            let mut s = s.borrow_mut();
            for v in spare {
                if v.capacity() != 0 && s.len() < 16 {
                    s.push(v);
                }
            }
        });
    }
}

/// For the report: tables gathered, and of them those written at their own place.
pub fn gathered_counts() -> [u64; 2] {
    [GATHERED[0].load(Relaxed), GATHERED[1].load(Relaxed)]
}
