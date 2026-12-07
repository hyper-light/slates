# Post-push `image_drain` spin, O(held) cost scans, `ChunkArena::purge` wrap-around keep drop, and `ChunkArena::remove_region` accounting/cursor bugs

- **Date:** diagnosed and fixed 2026-12-07 (`A-960`, commits `ba0d5ac62603` and `4bc9899c828f` on `clamber/w6-image-drain`).
- **Status:** fixed in `crates/server/src/{content_holder.rs,image_pages.rs,idle_sweep.rs}` and `crates/mem/src/arena.rs`.
- **Subsystem:** shard content-store image paging & catch-up (`§4.17`, `A-870` piece 2, `A-930`) and chunk arena free-page purging & region removal (`§4.2`, `A-98`, `A-105`, `A-742`).
- **Severity:** severe steady-state CPU burn (`30.5–39.4%` of shard-0 CPU after a 57k push) and elevated daemon peak RSS (`+138 MiB` on Git keep-alive, `185.5 MiB` held in shard-0's arena), plus three pre-existing `ChunkArena` bugs that dropped `give_back_keep`, double-subtracted `resident_free`, and stranded later regions' discardable free pages after removing a region under a paused purge cursor.

## Symptoms

1. **Post-push `image_drain` spin and `O(held)` cost scans:** After a 57k Mercurial push on Apple M5 Max, read-only `N = 64` HTTP `?cmd=heads` traffic spent `30.5–39.4%` of shard-0 CPU inside `content_holder::image_drain` and `image_pages::Encoder::mark`. Telemetry recorded `405,434` `vcs_store.image.cut_paid_slices` during the push and `+26,152` more during a 3 s read-only burst, `406,820` `encode_turns`, and `185.5 MiB` stuck in shard-0 `content_ranges.arena.allocated`.
2. **`ChunkArena::purge` wrap-around keep drop:** Once the orphaned-cut spin was eliminated so `ChunkWindows` was no longer frozen, `vcs_store::svn_import::tests::an_imports_arena_holds_its_keep_once_a_publication_releases_its_deferred_texts` failed deterministically (`0/10` pass): recorded resident free bytes reached `5,505,024 B` against a `~4.20 MiB` keep (`14` releases vs `18` expected).
3. **`ChunkArena::remove_region` `resident_free` double-subtraction:** `arena::tests::the_resident_free_count_is_what_the_regions_record_through_growth_and_shrink` failed at step 322 (`393216 != 458752`), under-reporting `resident_free_bytes()` whenever a wholly-free region carrying dirty free runs was removed.
4. **`ChunkArena::remove_region` stale `purge_cursor`:** Removing a wholly-free region `a` while a paused `purge_cursor` pointed inside `a` caused the resumed `purge(usize::MAX)` to return `visited == 0`, leaving a subsequent region `b`'s discardable free pages resident.

## Root causes

```mermaid
flowchart LR
  subgraph S["Bug 1: Orphaned unowed cut spin"]
    W["Stale image_catch_up wake or<br/>borrow_closed clears catching_up"] --> O["In-flight cut left with<br/>owed = None, remaining = empty"]
    O --> B["Every shard borrow_closed enters<br/>image_catch_up_slice -> image_drain<br/>+ O(|dirty| log |committed|) scan"]
  end
  subgraph P["Bugs 2-4: ChunkArena purge & remove_region"]
    F["Free arrives behind purge_cursor<br/>(purge_owed = true)"] --> E["Walk reaches arena end:<br/>returned done.more = false<br/>-> daemon clears give_back_keep"]
    R["remove_region(id) while<br/>purge_cursor = Some((id, off))"] --> D["Subtracted recorded_bytes twice;<br/>left cursor at removed id so<br/>next purge skipped later regions"]
  end
```

1. **Orphaned unowed cut & `O(held)` scans (`crates/server/src/{content_holder.rs,image_pages.rs}`):**
   - `image_catch_up_step` cleared `Encoder::catching_up` unconditionally even when driven from `borrow_closed`, and a stale `image_catch_up` wake after a cut had already committed could start a fresh cut with `owed = None` and an empty `remaining` set. Because `borrow_closed` checked only `cut_is_in_flight()` (not `owed()`), every subsequent shard borrow re-entered `image_catch_up_slice -> image_drain`, spinning forever.
   - `Encoder::cut_cost()` and `Encoder::in_flight_left()` walked every entry in `dirty` / `remaining` `BTreeSet`s and probed `committed` `BTreeMap` in `O(|dirty| log |committed|)` on every drain and `borrow_closed`. In addition, `image_drain` invoked `ContentStore::changes()` twice per drain and `Encoder::mark` allocated per-page `BTreeMap<Page, Vec<u64>>` temporaries.
2. **`ChunkArena::purge` wrap-around (`crates/mem/src/arena.rs:488`):**
   - When a resumed `purge` starting at `purge_cursor` finished walking to the end of `self.order` after discardable frees had landed behind the cursor (`self.purge_owed == true`), `purge` recomputed `self.resident_free` accurately but left `done.more = false`. `daemon::purge_if_idle` treats `!purged.more` as "arena settled" and clears `give_back_keep = None`, abandoning ~2 MiB of resident free pages behind the cursor. On the base branch this bug had been masked because bug #1 kept an unowed cut in flight, freezing `ChunkWindows` releases.
3. **`ChunkArena::remove_region` double subtraction (`crates/mem/src/arena.rs:862-877`):**
   - `remove_region` called `self.resident_free = self.resident_free.saturating_sub(removed.dirty.recorded_bytes())` right after `self.slots.swap_remove(at)` and then ran the exact same subtraction a second time at the end of `remove_region`.
4. **`ChunkArena::remove_region` stale `purge_cursor` (`crates/mem/src/arena.rs:868,884`):**
   - `remove_region` removed `id` from `self.order` without updating `self.purge_cursor`. When `purge_cursor` was `Some((id, offset))`, the next `purge()` looped over `self.order` waiting for `region == id` before setting `started = true`, never matched `id`, and skipped every remaining region in `self.order`.

## Fixes

1. **Generation-tokenized `CatchUpGuard` & spin-free `borrow_closed` (`crates/server/src/{content_holder.rs,image_pages.rs,idle_sweep.rs}`):**
   - `Encoder::start_catching_up() -> Option<u64>` issues a monotonic token and `stop_catching_up(token) -> bool` releases `catching_up` only on an exact token match.
   - `image_catch_up(token)` holds RAII `CatchUpGuard(Option<u64>)` (calling `with_state_counted` on drop and step) and runs `image_catch_up_task_slice(state, token)`, exiting immediately when `!owed()` and continuing across chained owed cuts unless publication was refused.
   - `borrow_closed` exits immediately when `!cut_is_in_flight() || !owed() || chunks_lent()` and never clears `catching_up`; `owed_unattended()` and `image_retry_owed` recover any unowed cut left by a refused publication.
2. **O(delta) `image_drain`, incremental cost caches, & private `CommittedPages` (`crates/server/src/{image_pages.rs,content_holder.rs}`):**
   - Maintain `Encoder::dirty_cost` (`insert_dirty`/`remove_dirty`) and `Cut::left_cache` (`pop_next_cut_page`/`push_cut_page`/`apply_committed_page`) incrementally in O(1), checked against serial oracles (`cut_cost_oracle`, `in_flight_left_oracle`) on every proptest step.
   - Encapsulate `Encoder::committed` in private submodule `committed_pages::CommittedPages` whose read accessors (`get`, `len_of`, `iter`) increment `CUT_COST_PROBES` under `#[cfg(test)]` so no code in `image_pages` can read `committed` without moving the non-vacuity counter.
   - Split `image_drain` into `drain_windows`, single-pass `drain_content` (one `ContentStore::changes()` call, skipping `clear_changes` when empty), and `drain_homes`; run-batch consecutive same-page coordinates in `Encoder::mark` with one `CommittedPages::get` per run; hoist `image_drain` once per `image_catch_up_slice` (`image_begin_drained`, `image_turn_inner`, `image_catch_up_step_inner`); gate held-peak counter writes (`note_held_drain_peak`, `note_held_borrow_peak`); and derive the drain log floor from `state.config.copy_slice_bytes()` (R3).
3. **`ChunkArena::purge` wrap-around (`crates/mem/src/arena.rs`):**
   - Set `done.more = self.purge_owed` at walk end and document both mid-walk resume and walk-end wrap-around semantics on `Purged::more`. Termination is strict because the wrap-around call clears `self.purge_owed = false` at start.
4. **`ChunkArena::remove_region` accounting & cursor advance (`crates/mem/src/arena.rs`):**
   - Deleted the duplicate `resident_free` subtraction right after `slots.swap_remove(at)`, keeping the single documented subtraction at the end of `remove_region`.
   - Added `ChunkArena::advance_purge_cursor_past(id)` called before `self.order.retain(|held| *held != id)`: when `purge_cursor` points into `id`, moves it to the next region in `self.order` at offset `0` (or `None` when `id` was last, preserving `purge_owed`).

## Regression tests

- `crates/server/src/image_pages.rs`:
  - `a_stale_catch_up_token_cannot_clear_a_successor_tasks_ownership`
  - `draining_a_small_delta_over_a_large_held_image_does_delta_work_not_held_scans` (also verified against a literal-revert mutant of `cut_cost` reading `committed.get`, which failed with `163,840 != 0` probes)
  - `an_unowed_cut_in_flight_does_not_spin_borrow_closed_and_recovers_on_retry`
  - `a_stale_catch_up_wake_after_a_cut_commits_does_not_orphan_a_cut_or_spin_borrow_closed`
- `crates/server/src/vcs_store/svn_import/tests.rs`:
  - `an_imports_arena_holds_its_keep_once_a_publication_releases_its_deferred_texts` (`0/10` at `5,505,024 B` before wrap-around fix -> passing at `3,923,968–4,186,112 B <= 4,202,496 B` keep after)
- `crates/mem/src/arena.rs`:
  - `a_resumed_purge_hitting_the_end_with_frees_behind_its_cursor_reports_more_and_finishes` (native + Miri)
  - `the_resident_free_count_is_what_the_regions_record_through_growth_and_shrink` (failed at step 322 before -> green after)
  - `a_removed_region_under_a_paused_purge_cursor_still_purges_later_regions` (failed with `visited == 0` before -> green natively and under Miri after)
