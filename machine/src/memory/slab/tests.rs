use super::*;

/// A chunk taken out of the directory leaves the other chunk of a
/// 64 KiB bucket they share findable (#2927).
#[test]
fn removing_a_chunk_keeps_its_bucket_neighbour() {
    let mut table = ChunkTable::new();
    // These synthetic addresses are directory keys only. Neither
    // lookup nor dropping a ChunkTable touches the payload.
    let a = 0x7000_8000_u64;
    let b = a + CHUNK as u64;
    let chunk = |addr| Chunk::new(addr as *mut u8, PageMeta::new(32, 8, 0));
    table.push(chunk(a));
    table.push(chunk(b));
    assert_eq!(table.position(b), Some(1));
    table.dir.unlink(a, 1, None);
    assert_eq!(table.position(b), Some(1));
    assert_eq!(table.position(a), None);
    table.push(chunk(a));
    assert_eq!(table.position(b - 1), Some(2));
    assert_eq!(table.position(b), Some(1));
    table.dir.unlink(a, 3, None);
    table.dir.unlink(b, 2, None);
    assert_eq!(table.position(b), None);
}

#[cfg(unix)]
#[test]
fn empty_nursery_chunks_go_back_and_are_carved_again() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(32, 8).unwrap();
    let per_chunk = CHUNK / 32;
    let slots: Vec<NonNull<u8>> = (0..per_chunk * 10).map(|_| slab.alloc_young(layout)).collect();
    // Keep one slot, marked, in the first chunk; free the rest.
    let kept = slots[0];
    unsafe { *(kept.as_ptr().add(16) as *mut u64) = 0xC011 };
    for &p in &slots[1..] {
        slab.free_young(p);
    }
    let before = slab.resident_bytes();
    let released = slab.release_empty_chunks();
    assert!(released >= 8 * CHUNK, "released {released}");
    assert_eq!(slab.resident_bytes(), before - released);
    // Nothing left to release, and the kept slot is intact.
    assert_eq!(slab.release_empty_chunks(), 0);
    assert_eq!(unsafe { *(kept.as_ptr().add(16) as *const u64) }, 0xC011);
    // Allocation goes on: the freed slots left, then released chunks.
    let again: Vec<NonNull<u8>> = (0..per_chunk * 10).map(|_| slab.alloc_young(layout)).collect();
    assert!(!again.contains(&kept));
    let mut uniq: Vec<usize> = again.iter().map(|p| p.as_ptr() as usize).collect();
    uniq.sort_unstable();
    uniq.dedup();
    assert_eq!(uniq.len(), again.len());
    // The released chunks were carved again, not new ones mapped.
    assert!(slab.chunk_count() <= 11, "{} chunks", slab.chunk_count());
}

/// A release takes the slots of the chunks it gives back off the
/// nursery free list and keeps every other freed slot on it, however
/// the two are interleaved (#3291: the relink reads no link again).
#[cfg(unix)]
#[test]
fn a_release_keeps_the_other_freed_nursery_slots() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(32, 8).unwrap();
    let per_chunk = CHUNK / 32;
    let slots: Vec<NonNull<u8>> = (0..per_chunk * 3).map(|_| slab.alloc_young(layout)).collect();
    let (a, b) = (&slots[..per_chunk], &slots[per_chunk..per_chunk * 2]);
    // All of the first chunk and every other slot of the second,
    // freed alternately; the third chunk stays in use.
    let mut kept: Vec<usize> = Vec::new();
    for k in 0..per_chunk {
        slab.free_young(a[k]);
        if k % 2 == 1 {
            slab.free_young(b[k]);
            kept.push(b[k].as_ptr() as usize);
        }
    }
    assert_eq!(slab.release_empty_chunks(), CHUNK);
    // The next allocations take exactly the second chunk's freed slots.
    let again: Vec<usize> = (0..kept.len()).map(|_| slab.alloc_young(layout).as_ptr() as usize).collect();
    kept.reverse();
    assert_eq!(again, kept);
}

#[cfg(unix)]
#[test]
fn empty_old_chunks_go_back() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(48, 8).unwrap();
    let slots: Vec<NonNull<u8>> = (0..(CHUNK / 48) * 6).map(|_| slab.alloc(layout)).collect();
    let mapped = slab.chunk_count();
    for &p in &slots {
        slab.free(p);
    }
    assert_eq!(slab.release_empty_chunks(), mapped * CHUNK);
    assert_eq!(slab.resident_bytes(), 0);
    // A new allocation re-carves a released chunk instead of mapping one.
    let p = slab.alloc(layout);
    assert_eq!(slab.chunk_count(), mapped);
    slab.free(p);
}

#[test]
fn slot_offset_test_matches_remainder() {
    for size in [1u32, 8, 16, 24, 40, 48, 56, 72, 96, 120, 136, 4096, 65536] {
        let meta = PageMeta::new(size, 8, 0);
        for rel in (0..70_000u32).chain([u32::MAX - 7, u32::MAX]) {
            assert_eq!(meta.is_slot_offset(rel), rel % size == 0, "size {size} rel {rel}");
        }
    }
}

#[test]
fn chunk_table_keeps_entries_across_segment_growth() {
    let mut t = ChunkTable::new();
    let n = SEG0 * 7 + 5;
    // Fake, non-overlapping chunk ranges (never dereferenced), offset so
    // they straddle 64 KiB buckets like real `mmap` results do.
    let first = |i: usize| ((i + 1) * CHUNK + 0x1234) as *mut u8;
    for i in 0..n {
        t.push(Chunk::new(first(i), PageMeta::new(8, 8, 0)));
        if i == 0 {
            let p0: *const Chunk = t.get(0).unwrap();
            assert_eq!(unsafe { (*p0).ptr }, first(0));
        }
    }
    assert_eq!(t.len(), n);
    for i in 0..n {
        assert_eq!(t.get(i).unwrap().ptr, first(i), "entry {i}");
    }
    assert!(t.get(n).is_none());
    // The directory resolves every address inside a chunk, and nothing
    // just past the last one.
    for i in [0, 1, SEG0, n - 1] {
        let start = first(i) as u64;
        for addr in [start, start + 1, start + CHUNK as u64 - 1] {
            assert_eq!(t.position(addr), Some(i), "chunk {i} addr {addr:#x}");
        }
    }
    assert_eq!(t.position(first(n - 1) as u64 + CHUNK as u64), None);
    assert_eq!(t.position(0x10), None);
}

#[test]
fn prune_nursery_chunks_keeps_survivors_in_list_order() {
    let mut chunks = ChunkTable::new();
    for i in 0..5 {
        let address = (0x7000_0000 + i * CHUNK) as *mut u8;
        chunks.push(Chunk::new(address, PageMeta::new(32, 8, 0)));
    }
    let record = |i| chunks.get(i).unwrap();
    let mut head = 0;
    for i in [3, 0, 4, 1, 2] {
        let chunk = record(i);
        chunk.link.store(head, Ordering::Relaxed);
        head = std::ptr::from_ref(chunk) as u64;
    }
    assert_eq!(list_indices(head), [2, 1, 4, 0, 3]);
    head = prune_nursery_chunks(head, &[false, false, true, true, true]);
    assert_eq!(list_indices(head), [1, 0]);
    assert_eq!(prune_nursery_chunks(head, &[true; 5]), 0);
    assert_eq!(prune_nursery_chunks(0, &[]), 0);
}

#[test]
#[cfg(unix)]
fn old_release_preserves_free_order_across_chunks_and_batches() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(32, 8).unwrap();
    let n = CHUNK / 32;
    let slots: Vec<_> = (0..n * 3).map(|_| slab.alloc(layout)).collect();
    let mut kept = Vec::new();
    for i in 0..n {
        slab.free(slots[i]);
        if i % 2 == 0 {
            let slot = slots[n + i];
            kept.push(slot);
            slab.free(slot);
        }
    }
    // A whole consecutive chunk between survivors spans many batches.
    for &slot in &slots[2 * n..] {
        slab.free(slot);
    }
    slab.free(slots[n + 1]);
    kept.push(slots[n + 1]);
    assert_eq!(slab.release_empty_chunks(), 2 * CHUNK);
    for expected in kept.into_iter().rev() {
        assert_eq!(slab.alloc(layout), expected);
    }
    assert_eq!(slab.release_empty_chunks(), 0);
}

#[test]
fn transferred_slots_receive_remote_frees_before_release() {
    let mut source = Slab::new();
    source.publish();
    let layout = Layout::from_size_align(32, 8).unwrap();
    let a = source.alloc(layout);
    let b = source.alloc(layout);
    let mut owner = Slab::new();
    let id = owner.publish();
    owner.absorb(source);
    let addresses = [a.as_ptr() as u64, b.as_ptr() as u64];
    std::thread::spawn(move || {
        for addr in addresses {
            assert_eq!(published_owner(addr), Some(id));
            assert!(remote_free(addr));
        }
    }).join().unwrap();
    assert!(owner.remote_frees_due());
    assert_eq!(owner.drop_empty_chunks(0, 1), 0);
    assert_eq!(owner.take_remote_frees(), addresses);
    assert!(!owner.remote_frees_due());
    owner.free(a);
    owner.free(b);
    assert_eq!(owner.drop_empty_chunks(0, 1), CHUNK);
    assert!(!owner.contains_slot(addresses[0]));
}

#[test]
fn slot_filter_preserves_order_at_every_batch_boundary() {
    // All masks and splits of six slots, including unknown membership.
    for mask in 0..64 {
        for split in 1..=6 {
            let mut slots = [[0u64; 2]; 6];
            let addresses = slots.each_mut().map(|s| s.as_mut_ptr() as u64);
            let empty: [bool; 6] = std::array::from_fn(|i| mask & (1 << i) != 0);
            let mut rows: Vec<_> = addresses.iter().enumerate().map(|(i, &addr)| {
                FreeClass::link(addr, addresses.get(i + 1).copied().unwrap_or(0));
                slot_row(addr, (empty[i] || i % 2 == 0).then_some(i))
            }).collect();
            let mut filter = SlotFilter::default();
            filter.apply(&mut rows[..split], &empty, split == 6);
            filter.apply(&mut rows[split..], &empty, true);
            let mut at = filter.first;
            for i in 0..6 {
                if !empty[i] {
                    assert_eq!(at, addresses[i]);
                    at = FreeClass::next(at);
                }
            }
            assert_eq!(at, 0);
        }
    }
}

#[test]
fn scan_preparation_marks_all_classes_after_the_last_tally_batch() {
    let mut slab = Slab::new();
    slab.prepare_scan(&mut []);
    let a = slab.young_class(Layout::from_size_align(32, 8).unwrap());
    let b = slab.young_class(Layout::from_size_align(48, 8).unwrap());
    slab.add_spare_chunk(a);
    slab.add_spare_chunk(b);
    slab.add_spare_chunk(a);
    let live = slab.alloc(Layout::from_size_align(16, 8).unwrap());
    let mut free = [0; 4];
    let mut occupancy = Occupancy { free: &mut free, rows: Vec::new() };
    for _ in 0..=ROW_BATCH {
        occupancy.push(3, 1);
    }
    occupancy.flush();
    slab.prepare_scan(&mut free);
    assert_eq!(free, [u64::MAX, u64::MAX, u64::MAX, ROW_BATCH as u64 + 1]);
    // Simulate stale spare markers on inactive records.
    for (i, state) in [(0, 1), (1, 3)] {
        slab.chunks.get(i).unwrap().state.store(state, Ordering::Relaxed);
    }
    slab.prepare_scan(&mut free);
    for i in 0..2 {
        slab.chunks.get(i).unwrap().state.store(0, Ordering::Relaxed);
    }
    assert_eq!(free, [u64::MAX - 1, u64::MAX - 1, u64::MAX, ROW_BATCH as u64 + 1]);
    #[cfg(unix)]
    {
        assert_eq!(slab.drop_empty_chunks(2, 0), 2 * CHUNK);
        assert_eq!(slab.drop_empty_chunks(2, 0), CHUNK);
        assert_eq!(slab.drop_empty_chunks(2, 0), 0);
    }
    slab.free(live);
}

#[test]
#[should_panic(expected = "invalid spare chunk index")]
fn scan_preparation_rejects_a_spare_outside_the_tally() {
    let mut slab = Slab::new();
    let cursor = slab.young_class(Layout::from_size_align(32, 8).unwrap());
    slab.add_spare_chunk(cursor);
    slab.prepare_scan(&mut []);
}

#[test]
fn promotion_keeps_existing_spares_and_detaches_all_used_chunks() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(32, 8).unwrap();
    let cursor = slab.young_class(layout);
    let promoted = slab.alloc_young(layout);
    slab.add_spare_chunk(cursor);
    let spare = slab.bumps[cursor].spare;
    assert_ne!(spare, 0);
    slab.finish_young(vec![promoted]);
    assert!(!slab.has_young_chunks());
    assert!(slab.bumps_clear());
    assert_eq!(slab.bumps[cursor].spare, spare);
    assert_eq!(slab.alloc(layout), promoted);
    assert_ne!(slab.alloc_young(layout), promoted);
    assert_eq!(slab.bumps[cursor].used, spare);
}

#[cfg(unix)]
#[test]
fn refills_reuse_the_latest_matching_released_chunk_across_spaces() {
    let mut slab = Slab::new();
    // One slot per chunk, with a second class differing only in alignment.
    let layout = Layout::from_size_align(CHUNK, 8).unwrap();
    let aligned = Layout::from_size_align(CHUNK, 16).unwrap();
    let other = slab.alloc(aligned);
    let first = slab.alloc(layout);
    let last = slab.alloc(layout);
    for p in [last, other, first] {
        slab.free(p);
    }
    assert_eq!(slab.release_empty_chunks(), 3 * CHUNK);
    assert_eq!(slab.alloc_young(layout), last);
    assert_eq!(slab.alloc(layout), first);
    // The matching list is exhausted. Never take the other alignment.
    let fresh = slab.alloc(layout);
    assert_ne!(fresh, other);
    assert_eq!(slab.chunk_count(), 4);
    assert_eq!(slab.alloc_young(aligned), other);
    assert_eq!(slab.resident_bytes(), 4 * CHUNK);
}

#[cfg(unix)]
#[test]
fn region_refill_finds_a_transferred_release_after_many_classes() {
    let mut source = Slab::new();
    let mut slots = Vec::new();
    for i in 0..35 {
        let layout = Layout::from_size_align(CHUNK / 2 + 8 * (i + 1), 8).unwrap();
        let slot = source.alloc(layout);
        source.free(slot);
        slots.push((layout, slot));
    }
    assert_eq!(source.release_empty_chunks(), slots.len() * CHUNK);
    let mut slab = Slab::new();
    let held = slab.alloc(Layout::from_size_align(32, 8).unwrap());
    slab.absorb(source);
    let (layout, expected) = *slots.last().unwrap();
    let cursor = slab.young_class(layout);
    slab.region_open();
    assert_eq!(slab.region_refill(cursor), Some(expected));
    assert_eq!(slab.chunk_count(), slots.len() + 1);
    assert_eq!(slab.resident_bytes(), 2 * CHUNK);
    slab.region_close();
    assert_eq!(slab.alloc_young(layout), expected);
    slab.free(held);
}

#[test]
fn a_limited_return_retires_in_table_order_and_keeps_free_order() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(CHUNK, 8).unwrap();
    let slots = std::array::from_fn::<_, 5, _>(|_| slab.alloc(layout));
    for i in [3, 0, 4, 1] {
        slab.free(slots[i]);
    }
    assert_eq!(slab.drop_empty_chunks(0, 2), 2 * CHUNK);
    for (i, p) in slots.iter().enumerate() {
        assert_eq!(slab.contains_slot(p.as_ptr() as u64), i >= 2);
    }
    assert_eq!(slab.alloc(layout), slots[4]);
    assert_eq!(slab.alloc(layout), slots[3]);
    assert_eq!(slab.drop_empty_chunks(0, 2), 0);
}

#[test]
fn byte_classes_reuse_only_the_current_tables_coil_tags() {
    let mut pools = [Slab::new(), Slab::new()];
    for (pool, sizes) in pools.iter_mut().zip([[32, 128, 256, 512], [256, 128, 32, 512]]) {
        for size in sizes {
            let layout = Layout::from_size_align(size, 8).unwrap();
            let first = pool.alloc_buffer(layout);
            let second = pool.alloc_buffer(layout);
            assert_ne!(first, second);
            pool.free_buffer(layout, first);
            pool.free_buffer(layout, second);
            assert_eq!(pool.alloc_buffer(layout), second);
            assert_eq!(pool.alloc_buffer(layout), first);
            pool.free_buffer(layout, first);
            pool.free_buffer(layout, second);
        }
    }
    for (pool, expected) in pools.iter_mut().zip([1, 3]) {
        let old = pool.old.as_ref().unwrap();
        assert_eq!(old.small[32 / 8], expected);
        assert_eq!(old.len, 4);
        for size in [32, 128, 256, 512] {
            let key = (size, 8);
            let via_tag = std::ptr::from_mut(pool.lookup_class::<true>(key));
            assert_eq!(via_tag, std::ptr::from_mut(pool.class_mut(key)));
        }
    }
}

#[test]
fn publication_skips_retired_records_but_keeps_released_chunks() {
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(CHUNK, 8).unwrap();
    let retired = slab.alloc(layout);
    let released = slab.alloc(layout);
    slab.free(retired);
    slab.free(released);
    assert_eq!(slab.drop_empty_chunks(1, 1), 2 * CHUNK);
    let id = slab.publish();
    // Another heap can already own the first address.
    assert!(!global::registered(id, slab.chunks.get(0).unwrap()));
    assert_eq!(global::owner_of_slot(released.as_ptr() as u64), Some(id));
    assert_eq!(slab.alloc(layout), released);
}

#[test]
fn retirement_is_terminal_and_recarving_requires_release() {
    let mut flags = 0u8;
    let mut transition = |event, count| {
        let request = [std::ptr::from_mut(&mut flags) as u64, count];
        // SAFETY: exclusive access to the byte and a valid request.
        let next = unsafe { coil_bootstrap_rc_chunk_transition(std::ptr::null(), request.as_ptr() as u64, event) };
        (next, flags)
    };
    assert_eq!(transition(0, 0), (u64::MAX, 0));
    assert_eq!(transition(1, 0), (1, 1));
    assert_eq!(transition(2, 1), (u64::MAX, 1));
    assert_eq!(transition(0, 1), (0, 0));
    assert_eq!(transition(2, 0), (1, 3));
    for event in 0..=3 {
        assert_eq!(transition(event, 1), (u64::MAX, 3));
    }
}

#[test]
fn directory_detaches_each_level_only_once() {
    let mut root = [AtomicU64::new(11), AtomicU64::new(22)];
    let base = root.as_mut_ptr() as u64;
    let mut cell = AtomicU64::new(base);
    let mut detach = |slot| {
        // SAFETY: the two valid indices name cells in root. The out-of-range
        // index is rejected before any leaf access. Leaf values are opaque.
        unsafe { coil_bootstrap_rc_detach_level(std::ptr::null(), std::ptr::from_mut(&mut cell) as u64, slot) }
    };
    assert_eq!(detach(65537), 0);
    assert_eq!(detach(2), 22);
    assert_eq!(detach(2), 0);
    assert_eq!(detach(1), 11);
    assert_eq!(detach(0), base);
    assert_eq!(detach(0), 0);
    assert!(root.iter().all(|slot| slot.load(Ordering::Relaxed) == 0));
}

/// Two heaps' chunks can share a 64 KiB directory bucket, so looking up a
/// live object can read the record of a neighbour whose heap has just gone:
/// it must stay mapped, and never name an address of the live chunk (#3544).
#[test]
fn a_record_stays_readable_after_its_heap() {
    let layout = Layout::from_size_align(CHUNK, 8).unwrap();
    let mut kept = Slab::new();
    kept.publish();
    let live = kept.alloc(layout).as_ptr() as u64;
    let mut records = Vec::new();
    for _ in 0..64 {
        let mut slab = Slab::new();
        slab.publish();
        slab.alloc(layout);
        records.push(std::ptr::from_ref(slab.chunks.get(0).unwrap()));
        drop(slab);
        // Another mapping would otherwise soon take the address.
        for &r in &records {
            // SAFETY: what a lookup past the directory does.
            assert!(!unsafe { global::names_slot(r, live) });
        }
    }
}

/// A table's record segment as long as a chunk, kept for the next table,
/// never comes back as a nursery chunk: its stale records would read as
/// live headers in the slot walk (a double close under `--memory arena`).
#[cfg(unix)]
#[test]
fn a_kept_record_segment_is_not_handed_out_as_a_chunk() {
    let Some(k) = (0..SEGS).find(|&k| (SEG0 << k) * CHUNK_BYTES == CHUNK) else {
        return;
    };
    let records: usize = (0..=k).map(|k| SEG0 << k).sum();
    let base = 0x7100_0000_0000_u64;
    for _ in 0..4 {
        let mut table = ChunkTable::new();
        for n in 0..records {
            table.push(Chunk::new((base + (n * CHUNK) as u64) as *mut u8, PageMeta::new(56, 8, 0)));
        }
        drop(table);
    }
    let mut slab = Slab::new();
    let layout = Layout::from_size_align(56, 8).unwrap();
    let kept = slab.alloc_young(layout);
    let (start, _) = slab.chunk_for(kept.as_ptr() as u64).expect("a nursery chunk");
    let words = unsafe { std::slice::from_raw_parts(start as *const u64, CHUNK / 8) };
    let first_slot = (kept.as_ptr() as u64 - start) as usize / 8;
    let stale = words.iter().enumerate().filter(|&(w, &v)| v != 0 && !(first_slot..first_slot + 7).contains(&w)).count();
    assert_eq!(stale, 0, "a fresh nursery chunk holds {stale} stale words");
}

/// A table's directory root and leaves never come from the record
/// segments an earlier table kept: with 64-byte records, segments 7 and 8
/// are as long as a root and a leaf, and their stale records would read
/// as directory entries.
#[test]
fn a_kept_record_segment_is_not_handed_out_as_a_directory_level() {
    let Some(last) = (0..SEGS).find(|&k| (SEG0 << k) * CHUNK_BYTES == reuse::LEVEL) else {
        return;
    };
    let records: usize = (0..=last).map(|k| SEG0 << k).sum();
    let base = 0x7200_0000_0000_u64;
    for _ in 0..2 {
        let mut table = ChunkTable::new();
        for n in 0..records {
            table.push(Chunk::new((base + (n * CHUNK) as u64) as *mut u8, PageMeta::new(56, 8, 0)));
        }
        drop(table);
    }
    let fresh = 0x7300_0000_0000_u64;
    let mut table = ChunkTable::new();
    table.push(Chunk::new(fresh as *mut u8, PageMeta::new(56, 8, 0)));
    assert_eq!(table.position(fresh), Some(0));
    for n in 1..4096u64 {
        let addr = fresh + n * CHUNK as u64;
        assert_eq!(table.position(addr), None, "a stale entry for {addr:#x}");
        let far = fresh + (n << 32);
        assert_eq!(table.position(far), None, "a stale entry for {far:#x}");
    }
}
