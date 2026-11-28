# w-perf (UI goal 93 part "An order of magnitude faster than competing servers, measured and recorded")

## 2026-11-25 ~16:30 PST
- LANDED 1c74dada9: hg_fetch_heap prints encoded_bytes.<family> and the gauges after the push.
- LANDED 6a55f46e7: the text cache's figures taken at the reply (they were a request behind).
- LANDED 317f5720e: A-926 part 1, high-water marks for the write log, slots and delta log; the sweep 12.58 M -> 3.50 M
  pages, 55.5 s -> 1.6 s loaded; A-826's flaky sweep closed.
- OWED: A-926 part 2 (the segment's log and snapshot regions); item 3 (the 35.7 MB keep) and the append rule wait on
  main's 57k rerun.
## 2026-11-25 ~14:30 PST
- LANDED 3f61d5429: A-923's entry names the replay path that read hg's named files back with old aways refused.
- LANDED f954135af: the owner's text cache in memory status (store.text_cache_{reserved_bytes,bound_bytes,walks,
  walk_bytes}); a read left part-way holds the bound as a walk.
- LANDED 6b3864cf9: the clone's scan churn: the store keeps its scan buffers, texts_by_tools a merge join into its
  answer (2,000 versions: 1,406,209 -> 305,865 B). Mantle unchanged.
- LANDED 42b3f2a85: lint run 51's splits (Encoder::turn, family_entries).
- WAITING (main's next 57k run): the walks rule (b), the reader's handle ends its walk on drop, if the gauges show
  walks x texts ~ 32 MB; the tail-page append rule if encoded_bytes.aways ~ publications x tail size.
## 2026-11-25 ~12:30 PST
- LANDED 69f2875ae: P7 closed in GAPS on main's after arm (settled resident free within the keep in all three rounds).
- LANDED c1ded2c5a: A-923, the Aways family keyed by let-go number (push of 20 let-goes: 47,887 -> 3,701 B
  re-encoded); old images' aways renumbered at restore (svn + hg restart reds); every capped cut read counts its page
  head (a read held up to 1.9x its cap); counters vcs_store.image.encoded_bytes.<family>.
- OWED: the kind-15 reader removed once every daemon has published since A-923.
- Next (main): the 32 MB texts.rs:708 holds after the 57k push (store test + text cache gauge in status); then the
  clone's mantle scan churn (upkeep.rs:341 reserve under scan_inner, 55.8%).
## 2026-11-25 ~09:00 PST
- LANDED 50b991d7f: (a) Region::residency_in_use; object_resident_bytes = mincore minus pages marked reusable (macOS).
  Red macos_residency: 32 MiB read resident after a purge, now 0.
- LANDED b2b4e00a7: (b) process.resident_bytes + process.footprint_bytes (macOS phys_footprint) in status;
  svn_import_storage prints footprint; BENCHMARKS method note (judge give-back on footprint on macOS, never RSS).
- LANDED 6e002e057: (c) a publication releasing deferred frees gives back past the arena's keep in the same step.
  Red 6,021,120 B vs keep 4,227,072, now <= 4,186,112.
- LANDED b8b3c741d: flake red (sweep publishes after the last tail): 4,939,776 B vs 4,202,496 pre-(c), 786,432 at (c).
- Reviewed w-svn's d02143977 (HOG hold derived): sound.
- Main runs P7's after arm on footprint. Next: (b) of the churn ruling (Aways by let-go order); asked main whether
  the churn evidence is in.

## 2026-11-25 ~05:00 PST
- LANDED 2ed3eb139: home read is one pinned task (bring-back to read); cadence grace rule removed. Red NotHeld unpinned.
- LANDED 084ffb65d: svn batch landing per-stage counters (flush, commit, apply, tail) for main's P7 rerun.
- LANDED f57e255d7: git re-bring proof (derivation fetches a let-go window again, same derived count).
- Flagged: P7 bound exposes svn Unstored on Linux geometry (w-svn fixing in landing.rs, top priority).
- Waiting: main's P7 per-stage sums (picks svn cut), hg clone peak vs 5,987 MiB at 2ed3eb139.

## 2026-11-25 ~03:30 PST
- LANDED f72985f75: 57k hg import A/B in BENCHMARKS (pipelined 77.49 s best vs 83.05 / 91.20, half the peak).
- LANDED 4d255fa9d: read-path cold trigger (vcs_share::read_backs): read-backs attributed by the store holding their
  object, let go past grant at each division (current_at), never pinned / home-held / younger than a cadence.
  Reds: 1,048,576 B vs 196,608 B grant; pinned; unattributed. P7 A/B (3.7x lower resident, +40% time) in BENCHMARKS.
- Next (main): svn import batch landings pipelined, as hg's segments.

## 2026-11-25 ~01:30 PST
- LANDED e6710411a: P7, svn import batch lands once its texts reach texts_bound (segment_bytes); Flush::Texts,
  flushed_texts. Red 16,777,216 B vs 2 MiB; oracle same history with/without. w-svn's go on staging.rs.
- Gave w-hg go on record.rs kept_again (C1 (2) B' manifest rule).
- Owed: main's git-2000 time/peak at e6710411a; 57k A/B (main's); pipelining svn batch landings if costly.

## 2026-11-24 ~23:30 PST
- LANDED d41c93388: hg import segment landing pipelined (one in flight, in order, texts on own durable answer; bound
  two segments < 4x segment_bytes). Red: 0 overlapped, waited ~= landing time. Main runs the 57k A/B.
- P7 next: svn import's content object climbs to 469 MiB resident with 2 publications; deferred 466 MiB only at the end.

## 2026-11-24 ~21:30 PST
- LANDED 1227afcb1: vcs_store.hg_import.segment_land_wait_ns / _max_ns (main reruns the 57k on it: 2,087 segments,
  peak 361 MB at 0d05da26e; the time question rests on the landings' share).
- LANDED 75005ae26 (in 8894c0096): svn storage A/B, git-2000: slates 468,604 KiB allocated vs FSFS 51,020 (9.2x;
  11.3x apparent); tests/svn_import_storage.rs; BENCHMARKS + GAPS. No storage change (changeset ruling).
- LANDED 567932413: mrc re-read of the key read last counted in place (red 2,529 inserts/1,766 runs; answers equal).
- Deltify job: none to build (A-842 closed it; deltas derived, never stored).
- Next (main): P7, what holds the arena's 489 MB deferred frees after the svn import, red first.

## 2026-11-24 ~18:00 PST
- Goal 93 hg R: measured the 57k import at 15e739357 (peak RSS 1,076,144 KiB, from 5.73 GB; one segment's file texts
  held whole, about 600 MB, set the content object's high-water). LANDED 0d05da26e: a segment is also cut once its
  kept file texts reach segment_bytes; counter vcs_store.hg_import.segments_cut_by_texts. Red 46 MB held vs 4.2 MB bound.
- hg_import_memory (ignored measurement) on main for main's 57k rerun.
- Logs' texts held until import lands: w-hg's after C1 (2)'s manifest piece.
- Next (main's close list): deltify job, then svn storage A/B against FSFS.

## 2026-11-24 ~16:30 PST
- LANDED 15e739357: every Mercurial replay lets go what it brought back from the changeset store (successor's unknown
  texts, restart's let-go ones) through hg_run::let_go_committed; counter vcs_store.hg_brought_back_let_go equals the
  asks. Reds (successor 0/6, restart 0/3 with the let-go out). GAPS: git keeps its pack as a live commit; svn nothing.
- Note to main: a restart asks only if the image published after the push's let-go.
- Free for the next piece.

## 2026-11-24 ~15:00 PST
- (b) LANDED 60b4de519 (A-636 part 2c-2, hg): a record replay asks the changeset store for texts/rows whose identities
  the content store never knew (batched by room, node::compute checked); counter vcs_store.hg_replay_unknown_asked.
  Reds proven with the fix out. w-hg reviewed. Owed (GAPS): what a successor puts back is never let go.
- svn: nothing owed; the Unlanded was my helper's sync settle. Helper split landed e423d42db.
- Pre-existing red handed to w-hg (theirs, P5): t_a687_an_import_and_a_recovery_serve_the_same_repository.
- Free for the next piece.

## 2026-11-24 ~13:00 PST
- Main's (a) LANDED 31bf5e5c7: a submit over a green whose repository a takeover adopted but has not rebuilt is
  refused Overloaded in made_commit::take_turn (Taken::Unbuilt), counted merge.made.unbuilt, logged once. hg/git/svn
  twins red with the fix out (committed v2 bare); hg and git resends land after the rebuild.
- (b) under way (A-636 part 2c-2's store objects): first checking whether svn's Unlanded is my test helper's sync
  settle (no fetch_svn) rather than the store; hg's missing parent texts after.

## 2026-11-24 ~06:15 PST
- A-887 takeover gap closed (readopt_with runs hg_named::bring_back_named_live, one planner to_bring).
- Recovery spin (r854 57k hg restart; likely r865 svn too): replay_reads/named_whole_files were cubic in a push's
  files; now n log n. e7596c80b. Red 2,000 files 94.7 s vs 1 s window. Bug record in docs/bugs.
- Anchor failed starts: the daemon marked serving before its shards' starts ended; the control loop marks it after
  boot now. 39a1dcd4a. Red recovery::a_daemon_serves_only_once_every_shards_start_has_ended.
- Reported to main: NotHead on an edit after a re-adoption (946484875, w-hg's to fix).
- Waiting on main's reruns: r854 57k hg restart, r865 svn use round. Queue after: A-887 git half; AC-2.1 QoS.

## 2026-11-24 ~04:50 PST: after A-887
- Lint splits of A-887's four complexity reds: 4d9d2fc0b (main: clean under clippy at 8f9e38262).
- hg_push_restart (ignored run, 57k via SLATES_HG_PUSH_SOURCE): 8f9e38262; local 400-changeset run 0/0, tip served.
  Main runs the 57k on the big Studio behind r851.
- edit_merge_bench verdict and LOADED_OVER judge p99 and p999: 7ff7c5276 (red: p999 1,164,984 ns read "within").
- Nothing queued. Disk: target pruned after each link (rcgu.o, duplicates), CARGO_INCREMENTAL=0.

## A-887 LANDED 2026-11-24 ~04:10 PST: main 7e356fa8b (split prep 8cd23c967 first)
- A push names each file whose bytes the content store holds whole (no green heap copy); a read that meets its let-go
  windows parks and brings them back by the revision the green's changeset names (vcs_store::hg_named::resolve_at, one
  resolver); a push brings back through its fork what went before its entry commits (clone_read gone); a replay reads
  only the runs a splice consumes (A-760 line, svn too); recovery rebuilds a green whose replay needs a store's index
  after the stores, its works via work_home.unbuilt.
- Reds green: naming, mount read, in-place edit, second work same bytes, restart (push only), restart (work edit; red
  without the order: ContentMissing v2). w-svn's reds, A-866 oracle, svn recovery tests green.
- Left / owed: main's rerun of the 57k lifetimes sampler (greens' 56 MB the gate); a takeover's re-adoption of an hg
  green brings back no named base (GAPS); git as its own piece.
- Next (queued, main's): edit_merge_bench's goal verdict judges p999 too (red: a run whose p999 alone crosses 1 ms
  prints OVER). The 84a Windows latency-path work moved to w-84a-win.

## CLOSE LIST (main 16:20, Ada's order): C1 goal 93 shared; R2 the hg import's peak -- status 2026-11-20 ~17:30 PST
- C1 CLOSED whole (inbox/main-from-w-perf-close.md):
  - svn storage A/B vs FSFS: a4b6a9a22 + 756104912 (records' deltas 33.2 MiB raw vs stock FSFS revs 41.0 MiB).
  - c3: 2502607c4 / 1df3d4700 (+ b51f908f2 WindowCache; replay 328 s -> 1.82 s).
  - deltify job: 1b168038c (merged e1d896547), form (A): `vcs_store::svn_deltify`, `Record::Deltified`, replay holds
    stored texts after the whole log. Test red (0,0,0) -> green (1,3,0).
- R2 (hg import 5.73 GB, through w-store's payload as ruled 15:40): IN PROGRESS.
  - b568499fe: revlog chains apply within two buffers (w-hg's question; red 263,219 -> 30,312 bytes charged).
  - Attribution: r16/r20/r22 invalid (wrong pid; MallocStackLogging and `heap` stall the daemon past its 1 s liveness
    window, the anchor kills it). r26: ps-only series + vmmap/footprint at done and landed only.
  - Dependency: w-store's slates-store (piece 3) not built (2b waits on main: hyper-rt sync channel); hg onto it is
    w-hg's C item. The cut through the payload waits on both; any non-whole-text share is cut now, red first.
- Main's 18:30 order, the derived per-path read form: DONE. fa5fd0023 (codec, T/H rows, reads, owner requests),
  c5d746f8b (first-landing T rows; reverted-text loop), 33465d641 (BENCHMARKS: p50 85-87 µs vs bar 91, 0/6,000 outside
  chain), 4f57efa69 (GAPS). w-store reviewed: keep as landed; closed begin/applied rows in bc0677af9.
- R2 now: w-store's memtable fix 71db6d157 unblocks w-hg. Waiting on w-hg's C1 to move the IMPORT onto the store
  (agents/w-hg-c1 has the push); asked w-hg 21:00. Then: measure import peak RSS vs .hg 87.8 MB (release, big Studio,
  ~/.cache/w-perf/bench/hgmem.sh, ps-only + footprint at landed).
- New findings (GAPS only, not worked): A-722 p3's partial clone 1.4-1.5x slower (sent to w-git; now on w-git's P list);
  same per-link apply loop in hg index.rs ~710 and import/record.rs ~1629 (told w-hg).
Brief: ~/.local/state/slates-fanout/briefs/w-perf.md. Supervisor: SendMessage to "slates-7a".

## Piece 1: A-699 harness + STOCK baselines (git daemon on git/git; then hg serve, svnserve) -- started 2026-11-19
- Predecessor g309's harness: branch agents/g309-scale (a303f3474, crates/cli/bench/git_scale.sh, wip x2, pushed).
  Studio scratch from g309: ~/.cache/g309-scale (src.git = git/git bare at f7de81456940), ~/.cache/g309-target.
- g309's numbers (r526, RUNS=1): stock git daemon push 30.3 s, clone 13.5 s (fsck clean, 1027 refs, 424,851 objects).
- LANDED 2026-11-20 ~04:55Z: main 3691deb5c..9f0851ea0 (piece + merge). Studio r7 (baselines, 04:21-04:47Z), svn tree
  check verified on a 20-commit dump (4,872/4,872). Studio scratch ~/.cache/w-perf: hg-src (Mercurial repo 57035),
  data/git-5000.dump (992 MiB), bench/, clone/ (shallow; read scripts via `git show FETCH_HEAD:...`).
## Piece 2: slates' numbers against those baselines (next)
- Main's rule: own target ~/.cache/w-perf-target (never ~/.cache/slates-local-target); release binary built from the
  named commit; keep >= 20 GB free.
- 2026-11-20 ~04:55Z: release slates built on the Studio from main 9f0851ea0 (A-704 in):
  ~/.cache/w-perf-local-target/release/slates (3m11s, CARGO_BUILD_JOBS=8); its source ~/.cache/w-perf/src-main (depth 1).
- git stock+slates (r13): stock run 1 push 17.8 clone 12.2 (checks identical); slates whole push FAILED: shard 10 spun
  1046 ms without a step, anchor killed the daemon, git "unable to rewind rpc post data" then hung (killed). Evidence
  ~/.cache/w-perf/evidence/. Reported to main; w-git owns the fix (main ~05:05Z), will tell me when it lands.
- Branch agents/w-perf-p2 (worktree ~/slates-work/w-perf-p2), commit "wip: hg_scale.sh measures slates' Mercurial site"
  (SERVERS/SLATES env; start_slates = anchor --vcs-http, repository create --tool hg, token as Basic password via auth.*).
- r19 (hg, SERVERS=slates, RUNS=1, log ~/.cache/w-perf/logs/hg-slates.log, work ~/.cache/w-perf/work-hg2) started
  ~05:00Z; kiln dropped (cert rotation ~05:09Z) before I read it. NEXT: read that log; if it worked, run
  SERVERS="stock slates" RUNS=3 and record; svn's slates side waits on the svn:// listener's repository lookup (A-689).
  Then git once w-git's spin fix lands. Then piece 3 (profile -> ranked plan to main).
- ~05:30Z hg by use: whole push 413; chunked 2000 and 250 also 413; import refused PastRoom{room:278528}. Reported
  to main (w-hg owns). A-710 (`slates repository import NAME PATH`) LANDED main 5c6eb940d with hg_scale.sh's slates
  side (SERVERS, SLATES, PUSH_CHUNK, SLATES_FILL=import). Test: Studio `cargo test -p slates-cli --bin slates
  repository` 3/3, fmt clean. Studio release binary now at 543606da3 (~/.cache/w-perf-local-target).
- NEXT: svn slates side (A-695 lookup + CRAM sign-in landed): svn_scale.sh SERVERS/SLATES, fill by
  `slates repository import project git-5000.dump` (svn), then svn:// checkout/log/commit/update vs svnserve.
- ~06:20Z LANDED main a11712269: svn_scale.sh slates side + KEEP_LOGS + svn rows in BENCHMARKS.md (1,000 revisions,
  main bc2803d66: import 1.874 vs svnadmin load 62.817; log 0.062 vs 0.140; checkout/commit/update even) and the
  blockers list. Reruns sent: svn 5000 at 9ea6e1311 still capped at 1,685 (w-svn = slates-work-3d); hg A-711 at
  bc2803d66: 413 gone, shard 10 spins 1,152 ms, daemon killed (w-hg = slates-work-09). Studio binary = bc2803d66.
- WAITING on: w-git push-spin fix, w-hg unbundle slicing + import PastRoom, w-svn green_chains cap. On each landing:
  rebuild release on the Studio (~/.cache/w-perf/src-main, target ~/.cache/w-perf-local-target), rerun that tool's
  harness SERVERS="stock slates" RUNS=3 KEEP_LOGS=..., record rows.
- Meanwhile piece 3 (profile slowest working paths -> ranked plan to main): svn checkout/commit (client-bound?),
  import memory (2.5 GB for 1,000 revisions).
## Piece 3: profile -> ranked plan (started ~06:30Z 2026-11-20), Studio, release bc2803d66
- svn checkout (1,000 revs): wall ~4.2 s both; client user 0.48 sys 2.78 (client-bound); server CPU slates 0.12 s vs
  svnserve 0.56 s. log: server CPU ~0 both.
- Footprint after import: 250 revs (85 MiB dump) ~920 MB; 500 (144 MiB) ~2,060 MB; 1,000 (223 MiB) ~2,430 MB
  (MALLOC_LARGE/SMALL ~2/3, VM_ALLOCATE (content pool) the rest). `status --json` has no memory counters.
- malloc_history (MallocStackLogging=1 on the anchor; daemon inherits), 250 revs, live heap 577 MiB:
  Importer::import 118.7; Repositories::apply_advanced 86.5 (259 allocs, ~334 KB/revision); merge history
  Value::whole 51.9; Partition::apply_green_checkpoint 46.8 (2 allocs); Green::commit 43.9; UnitSet::whole 42.7
  (segment, fixed); apply_repository 39.7 (257); merge engine apply 31.5+20.5; thread stacks 47 (fixed).
  Virtual only: timer Wheel::new 898 MiB (39 MiB a shard), segment/content-pool maps.
- Plan sent to main ~06:45Z; awaiting its pick.
- Slope 250->1000 (mh-250/mh-1000 on Studio ~/.cache/w-perf/prof): all linear. M2 corrected: the "Importer" heap is
  svn records' Repository.contents (texts whole), and the green's content pool holds the same files: texts held
  twice. Reported to main + w-svn (slates-work-3d); awaiting main's ruling on M2 (w-svn's code).
- LANDED main 183dd0e23: BENCHMARKS.md "Where the svn server's time and memory go, ranked" (T2 + M1-M5).
- Worktree now ~/slates-work/w-perf-plan (agents/w-perf-plan). Waiting on: w-git push spin, w-hg sliced intake +
  import PastRoom, w-svn green_chains; main's M2 ruling. On each: rebuild on Studio, rerun harness, record.
## A-715 (claimed; main's ruling ~07:00Z): svn texts held once (A-64), after w-svn's charging fix (A-714)
- Readers of Repository::content: records.rs (properties, Contents::mergeinfo, ReadSource::text/properties,
  drive::Green::text), Transaction::content/store/take_fresh_contents (importer delta base + dedupe), export.rs:542,
  svn_commit.rs text_bytes (fresh or records). Engine: Green::content_ref_at(path, version) -> Cow (version N = rev N).
- Seam proposed to w-svn (slates-work-3d) ~07:10Z: contents keep property lists only; texts -> TextPlace{path,
  revision,len}; a lent TextSource (green content_ref_at); log entry's record drops text bytes (green version carries
  them); rebuild replays green then records. Asked: green history trimming? which files A-714 touches?
- Also queued (main): git read path vs git daemon (clone, blob:none, shallow; git/git cut v1.0.0, whole if it fits)
  once w-interop's A-713 clone rows pass (w-interop r22).
- LANDED fdef525e3 (on main, checked): git row at cut v1.0.0 (release 82d3538b0): clone 2.816 vs 0.300 (9.4x slower),
  blob:none 1.092 vs 0.180, push 0.665 vs 0.310; sample: 72% of clone CPU in slates_git::store::deltas::Search::step.
  T4 (reuse deltas) proposed to main; awaiting ruling (w-git's area). A-716 seam awaiting w-svn's reply.
- A-716 seam agreed with w-svn (~07:40Z) with a change: green history IS trimmed (checkpoint_green folds below the
  floor, f37a96515), so texts are keyed by ContentIdentity in a store surviving folding, not (path, revision). The
  record's text bytes leaving the log entry also shrinks apply_advanced's ~245 KB/rev (w-svn hands that to A-716).
  A-714 touches db repository.rs + repository/entry.rs, server repository/push.rs, svn_commit.rs, vcs_store.rs.
## A-718 (main's ruling ~07:35Z; A-717 was w-git's): git deltas computed once and kept; clone streams stored deltas
- Done when: clone --mirror, blob:none, shallow re-measured vs git daemon on the Studio (cut v1.0.0), memory before
  and after, recorded. Ask w-git: can its sliced intake (A-717) record each pushed object's delta as it arrives?
- A-718 built: branch agents/w-perf-plan (pushed as agents/w-perf-a718), land worktree ~/slates-work/w-perf-a718-land
  (agents/w-perf-a718-land, squashed + merged main). Local green before merge: server t_a718+t_a682 6/6, git 2/2, fmt.
  Re-running server test on merged tree (main changed vcs_store.rs, A-714). Studio A/B (cut v1.0.0): clone-again
  2.766 -> 0.912 s (stock 0.342), blob:none 1.076 -> 0.558, shallow 0.154 -> 0.118, first clone 2.791 -> 4.293,
  RSS end 384-388 -> 482-513 MiB. w-git agreed A-718 lands first.
- svn 5,000 import at b705a24c5 (A-714 in): 3,540 revisions then Unpublished (record profile 803 MB > 747 MB segment
  region); svn commit after it E160004 green not at youngest (w-svn bug). Sent main + w-svn.
- QUEUE (main/Ada, ~08:00Z): A-718 land -> A-716 (svn texts once) -> concurrent-push load test (slim protocol client
  replaying a recorded receive-pack, then hg unbundle, svn commit; 1/10/100/1,000/10,000+; per-push memory,
  completions, refusals, p50/p99, footprint; sizes derived; RAM only) -> register entry objects named by identity
  (every tool; seam with w-svn).
- A-718 LANDED main 156f4437d (checked on origin/main). Merged-tree rerun green (server 6/6, fmt). Main had reversed
  "A-718 first" after it landed; told main. w-git's store-once intake merges over it.
- NEXT: A-716 (svn texts held once, keyed by ContentIdentity surviving checkpoint folding; record's text bytes out of
  the entry). Then the concurrent-push load test. Then entry objects named by identity (every tool).
- A-716 slice 1a LANDED main 5efce021a: merge held.rs identity table (hold_path shares the file block; hold_bytes;
  held; release_held; set_held_room; AtRoom/Holders/NoFile/NotHeld). Tests merge --lib held_tests 3/3 local.
  Worktree ~/slates-work/w-perf-a716 (agents/w-perf-a716). Load test draft on agents/w-perf-pushload
  (crates/cli/bench/push_load.py), worktree ~/slates-work/w-perf-pushload.
- NEXT: slice 1b: a green op that sets a path from a held identity reusing its block (ops-doc OpKind? or a
  push-builder op): read crates/merge/src/ops_doc.rs + push.rs; no re-hash on VFS path. Then 1c: held table in the
  checkpoint (new format version, presence byte like copies). Then load test (+ svn 5000 re-run after A-721: region
  wall, commit lands, log names it -> w-svn + main). Then svn slices 2-3 (seam with w-svn). Then entry objects by id.
- LANDED 54fa10ec5: push_load.py + BENCHMARKS (N=1/10/100 all ok; ~250-300 MiB kept per 3.4 MB push; 1,000 would OOM;
  attribution put_object 69.1 / entry 63.5 / arena 63.7 MiB). Main: 1b/1c OFF (Ada: push = work, content once by
  identity, D-28/§4.11/§4.17.1). No more load on the shared box until the plan is approved.
- Convergence plan sent to main ~10:00Z: S1 entries hold no file bytes (me, now); S2 history latest value = file block,
  held.rs stays as identity index, hold_bytes goes after S3/S5 (me); S3 git intake blobs as work ops + index (w-git);
  S4 svn records by identity (w-svn + me); S5 hg (w-hg). Bound: per-connection window + admission refusal, TCP flow
  control as backpressure.
- NEXT: S1: read crates/server/src/vcs_store/record.rs (RecordWriter, record_of) + repository/push.rs + db entry.rs;
  git entry record: keep moves + non-blob objects; blobs named by id, bytes in store; replay path reads them.
- A-723 S1 LANDED main de50bf0f5 (claimed on ledger 9f52804): git record v2 = names + pack as sent (Session::take_pack;
  pack::of_whole for server commits); replay via unpack reader (StoreBases, ReplayRefused::Pack); v1 still read.
  Tests local: server vcs_store:: git_push 58/58 on landed tree; git receive:: 46/46. Amendment written (end state,
  push bound, S1-S5, hot/cold duplication, owed: bounded parts across entries; held objects left out).
- S4 split with w-svn: its slates-svn slice 1 (TextSource trait, records name texts) now; my server slice 2 after
  (TextSource over Green::held, svn_commit drops text bytes from record, rebuild replays green first, held table
  in checkpoint or re-held at rebuild).
- NEXT: S2 (merge engine: content history's latest value names the file's block instead of a chunk copy). Then
  S4 server slice. Then bounded parts across entries. push_load re-run after S3 (w-git A-722).
- Worktree: ~/slates-work/w-perf-a723 (agents/w-perf-a723). Disk this Mac ~44 GB free now.
- ~11:30Z: found the 747 MB wall = partition SNAPSHOT (db replay.rs snapshot -> anchor publish Snapshot slot), the
  sum of all retained records; "bounded parts across entries" would not help -> not built. Main ruling (option 2):
  repository bytes leave the snapshot, become content in the anchor's content regions, entries name identities.
- S2 handed to w-engine; my notes at progress/w-engine-notes.md (state branch 87a26ad).
- Design draft sent to main ~11:40Z: vcs ContentStore windows in the shard's chunk arena (A-64 anchor content object),
  its table in the shard recovery image; git record v3 = names + pack root identity; order: content in arena ->
  shard image published -> entry commits; recovery: images first, then records; replication content before record.
  Slices (a) store over arena + image, (b) record v3, (c) svn via S4, (d) replication order. Awaiting OK + A-number.
## A-727 (claimed, ledger 5f5f1d6; main OK ~11:50Z): repository bytes as content in the anchor arena
- Design (sent to main, approved): vcs ContentStore windows in the owner shard's chunk arena (A-64 anchor content
  object), its table (identity -> extent ref, form, holders, lists) in the shard recovery image, recovered BEFORE the
  partition's records; records name identities (git v3: names + pack root identity); GROUP COMMIT: entries wait on
  the next image barrier, one barrier covers every push written before it (main's requirement; measure at load).
  Replication: content before record.
- Slices: (a1) slates-vcs: storage seam in ContentStore (`Box<dyn WindowStore>`-like, heap default; no generic
  ripple into git/hg/svn which take &ContentStore). (a2) server: arena-backed window store over the shard's
  ChunkArena (state.store owns the arena; vcs_stores separate -> access by extent handle; mirror how vfs ChunkStore
  reads extent bytes); deferred-free rule (A-64: a block the committed image names is not reused before a newer
  image commits). (a3) image section: vcs content table in the shard image + recovery restores ContentStore entries
  before records replay. (b) git record v3. (c) svn via S4. (d) replication order test.
- Facts: ContentStore today = BTreeMap<ContentId, Held{bytes: Box<[u8]>, form, holders}> (crates/vcs/src/content.rs
  insert_new ~412); ChunkArena API crates/mem/src/arena.rs (alloc/free/give_back/lock_extent, Extent{..});
  partition snapshot publish crates/db/src/replay.rs snapshot (~673); anchor segment publish refuses past slot
  (crates/anchor/src/segment.rs ~1041).
- NEXT: read vfs ChunkStore (crates/vfs/src/content.rs / chunk store) for extent read/write + how the shard image
  (vfs recover.rs to_image / encode_image_into) lists blocks; then write the A-727 design amendment (docs) and land
  it; then (a1).
- A-727 design LANDED main 41f183ce6 (docs only). Build slices next: (a1) read seam in slates-vcs ContentStore::windows
  (9 production readers in git/hg/svn/server) -> copy-out read_into / Cow; heap storage behind a seam. Then (a2) arena
  storage via vfs ChunkStore (open/write_open/seal/read_extent_into/claim_chunk_blocks/adopt_chunk), (a3) image
  table + recovery before records, (b) git v3, (c) svn, (d) replication. Group commit for image barrier per push.
- A-727 (a1) in progress, worktree ~/slates-work/w-perf-a723 (agents/w-perf-a723): ContentStore::windows and
  window_at answer Cow<[u8]> (get stays &[u8]: lists/tables are the store's own metadata, kept in memory); readers
  adapted: git derived/tree.rs, store/upload.rs (868 &first, 917, 951 Cow::Borrowed(made_window), 1377, 1599),
  store/views.rs as_kept -> Option<Cow> (a borrowed window lent, an owned one kept like assembled); hg import/record.rs,
  push/held.rs, render.rs, serve/indexed.rs (copied generic over AsRef, framed chains Cow MARKER, lend counts borrow);
  server commits.rs, record.rs; vcs blame.rs; tests oracle.rs, hg tests/import.rs, vcs content tests. Compiles.
  Focused tests running (vcs content/derived, git store/derived/upload, hg serve/import/push/render, server vcs_store/git_push).
- A-727 a1 LANDED main f8c9c95cd (windows/window_at -> Cow; readers moved; fixed w-git's intake.rs on merge). Tests
  local on landed tree: server 63/63; earlier vcs 51, git 167, hg 111.
- Seam with w-balance (Studio-2, kiln id 01a1f7b42ec27702a195501719d3f919; reach by agents_send): agreed. Its
  HomeTicket + homes::image_begun(g)/image_published(g)/published(origin,ticket,budget) on main 93c0e64cc. Windows
  live on identity-home shards (homes.rs); owner image carries non-home rows {identity,len,home}. Batch forms after a3.
- By-use at f8c9c95cd: push_load N=1/10/100 = 205.9/165.9/40.2 MiB a push (was 300.8/289.9/248.8), all ok.
  hg import of Mercurial repo: crash loop (shard 9 spins >1 s at every restart, 11 restarts) -> w-hg + main.
- NEXT: (a2) arena storage on one shard (windows homed here) for slates-vcs ContentStore: storage seam (heap vs
  arena), arena backed by the shard's vfs ChunkStore (open/write_open/seal/read_extent_into); then (a3) image table
  + recovery + barrier hooks image_begun/image_published; then (b) git v3; S4 slice 2 (svn texts via WithTexts).
- ~13:00Z rulings: A-727 (a2) = option (i): repository store's OWN chunk arena per home shard behind a storage seam,
  extents from the anchor content pool under its own owner-tag range (per home; w-balance's holdings read from it),
  its own image section + recovery; no ripple into git/hg/svn. Rule (B): green = head files (hot); repository store
  = compressed history (packs as sent, revlog/svndiff deltas) + tool metadata, NEVER inflated file bytes; non-vacuity
  counter "blob put into the repository store" asserted 0 on a push once S3 lands. S4 slice 2 after (a3): when the
  head moves the old head's delta must be durable in the repo store before the green folds that version; test fold ->
  restart -> svn cat -r N.
- (a2) step 1 (slates-vcs): WindowStorage seam (heap impl default for tests/tools); windows go through it, lists/tables
  stay in the store's memory; get() lends lists/tables only (git derived/tree.rs:813 gitlink read -> windows()).
- (a2) step 1 built in worktree ~/slates-work/w-perf-a723 (uncommitted): slates-vcs WindowStorage trait (put/read/
  release), StoredWindow handle, HeapWindows default, ContentStore::with_storage, Held.kept = Kept::Here (lists, tables,
  derived) | Kept::Stored{window,len} (windows); get() lends Here only; new bytes_of() reads any form (Cow); release
  copies a stored window out then releases it; ContentRefused::Storage; git derived/tree.rs gitlink read -> bytes_of;
  vcs tests moved to bytes_of; new test windows_kept_by_a_storage_that_copies_out_read_and_free_as_the_heap_store_does.
  vcs content:: 8/8. Dependents' tests running. Then: land step 1; step 2 = server ArenaWindows over a repository
  ChunkStore per shard (pool owner-tag range), then (a3).
- (a2) step 1 LANDED main 6b1fb644f (WindowStorage seam, HeapWindows, with_storage, Kept Here/Stored, bytes_of,
  len_of; readers moved incl. homes read_here, kept_fragments). Landed tree: server 72/72, git store 87/87.
- hg import re-run (A-732, w-hg's fix) running on Studio as kiln r66 (log ~/.cache/w-perf/hgimp2.log/.out, evidence
  hg-import-2.log). Report result (completes/typed refusal, no spin/restart, RSS) to w-hg (slates-work-09) + main.
- NEXT (a2) step 2: server ArenaWindows: a repository ChunkStore per home shard (vfs ChunkStore over a ChunkArena whose
  ExtentSource = ContentPool with a distinct owner-tag range; content_pool.rs owner word = partition+1 today),
  installed via ContentStore::with_storage where VcsStores.content is made; reads via read_extent_into (copy-out).
  Then (a3): image section for the repository arena's chunk table + recovery before records + homes::image_begun/
  image_published hooks + group commit; then (b) git record v3; then S4 slice 2 under rule (B).
- (a2) step 2 PARKED on branch agents/w-perf-a727-a2s2 (08cb0ddd0): ContentPool::open_repository (owner
  partitions+partition), daemon repository_windows(), ArenaWindows (seal/read-copy/free; tests pass), VcsStores::
  with_windows wiring. FINDING: in a real shard the repository arena is starved: first put ArenaExhausted, grow adds 0
  (volume arena holds the slice's pool extents); hg_made t_a731 test fails with it, passes with heap storage. Also the
  shard budget tracks only the volume arena. Asked main to rule: (i') layout range per slice, (i'') budget-grown +
  balancing, or (ii) windows as chunks of the volume ChunkStore lent per step (recommended). Waiting.
- hg import re-run (A-732) r66 still running on Studio (or done: check logs hgimp2.out / evidence/hg-import-2.log).

## A-727 (a2)(ii) -- LANDED 2026-11-20 479f950ed (merge d962caeb7 + second merge; merge-base confirmed)
- Windows = chunks of state.store.content (ChunkWindows), lent per step by swap+guard (vcs_store::Lent, lent_state,
  take_chunks/give_chunks for lfs). Unmade storage lent too; arena grows from pool on demand, budget extended at
  hand-back; release outside a lend frees at next lend. Parked branch agents/w-perf-a727-a2s2 deleted (remote).
- Fixed slates-vcs 3 red tests from my f3429bdcd (get() Here-only) -> bytes_of/len_of.
- Merged tree: server lib 954/954 run (skip content_ranges a_sweep_completes: A-744 test spins a debug shard alone,
  reported to main), vcs 100, hg 356, git 557.
- PRELIMINARY (debug build, not a benchmark): swap pair lend_in+hand_back 153 ns; ChunkStore 560 bytes. Release figure
  owed on the big Studio (adas-mac-studio.local-2) via kiln.
- r66 (hg import) was a pre-A-740/pre-98bcb0002 build: NOT current. Main wants an interleaved A/B on the big Studio:
  b1d001601 vs 5ad8dea09-or-later, wall time, peak RSS, record bytes; A-740 spin line names the task; whether spin
  recurs after each restart or only on CLI retry -> w-hg (slates-work-09) and main.
## NEXT
1. vcs_store::tests::assert_made_again_whole holder mismatch after a plain git push (create, update main): live store
   has extra holders vs rebuilt. Failing test first; make assert_made_again_whole usable in git_push tests.
2. hg import A/B (above). 3. release swap cost on big Studio. 4. main: daemon_edge long-history fetch flaky (A-718
   encode in long turns) -> slice encode under step budget or encode at intake. 5. (a3), w-balance review, S4 (c).
- 78d5454a4 LANDED (holders made-again: live store compared settled; test t_a727_a_plain_push_then_its_update...).
- hg import A/B: kiln r72 building release A=b1d001601 (src-A, tgt-A) and B=main de381e643 (src-B, tgt-B) on Studio
  d1323898 (~/.cache/w-perf/bin/slates-{A,B}). Then ab.sh: A1 B1 A2 B2, wall, daemon peak RSS, status --json, spin
  lines (A-740 task), restarts, timestamps to correlate spin vs restart vs CLI retry. Release swap probe in src-B.
- w-balance record.rs v3 edit: not pushed yet (no branch touches record.rs).
- main: the B run of the hg A/B is also the S5 import-half "before" (records full texts in A=b1d001601; B has
  98bcb0002 delta+base). Record wall, peak RSS, record bytes per run, best of N with all N, in BENCHMARKS.md.
  Record bytes: bench-only eprintln "w-perf-bench: hg import record N bytes" patched into both src trees after
  writer.finish() in hg_import.rs (not committed). Driver: local ~/.cache/w-perf/studio/ab.sh -> Studio.
- w-git run request A-722 part 3 (82ff3bc79, in B): push_load.py / git_scale.sh rerun on bin B after the A/B.
- w-balance: agreed they write names_to_content/names_from_content; I call them in record v3 (A-727 b).
- Local: build with CARGO_INCREMENTAL=0; delete debug/incremental at each landing.
- r75 (Studio, bg): rebuild A/B with bench line, release swap probe (src-B, -> ~/.cache/w-perf/swap-probe-release.txt),
  then ab.sh 3 rounds CAP 1800 (out ~/.cache/w-perf/ab/<ts>/results.tsv + per-run .log/.out/.peak).
- main dropped the bisect (cause established, fixed 479f950ed). No compound rm over variable paths (kiln gate).
- w-balance: rows codec on main slates_vcs::rows (0011a4606); their record.rs v3 branch lands right after my a3.
- NOW (local, while r75 runs): A-727 a3 -- image table of ChunkWindows' chunks + recovery before records.
- A-727 a3 LANDED 782eb711c (windows as held pieces kind 11; restore before volumes; release_unheld after replay;
  test daemon::tests::t_a727_repository_windows_survive_a_warm_restart_in_the_shard_image). Told w-balance + main.
- Local target now ~/.cache/w-perf-local-target.noindex (old one wiped, 45 GB), CARGO_INCREMENTAL=0.
- r75: release swap pair 38.83 ns (10M rounds), ChunkStore 560 B. A/B round 1: A-1 cap 1800 s, RSS 23,969,952 KiB,
  record 10,049,541,313 B; B-1 record 4,657,833,574 B; both loop: record finished -> landing spins (import.rs:235
  task) -> restart -> CLI retry re-imports. Reported to main + w-hg. Rounds 2-3 running; then BENCHMARKS.md entry.
- NEXT: A-727 (b) record v3 is w-balance's branch (I review the call site); push_load/git_scale rerun on bin B for
  w-git's A-722 p3 after the A/B; main's daemon_edge long-history flake (A-718 encode in long turns).
- 8fac3f04f LANDED: fetch's encode wait bounded to LIVENESS_BUDGET_NS + encode_behind task (A-718 continued).
  Long-history push edge test still flaky (push answer; reported to main, not taken).
- w-balance: barrier driven by held_committed (3f4996b5f); v3 names each names window (count + 32 B/window),
  lists not imaged; v3 waits for main's f+1 ruling. I review their record.rs call site.
- w-hg cutting hg record (file deltas); will ping for rerun. hg A/B r75 rounds 2-3 running -> BENCHMARKS.md.
- NEXT after A/B: push_load/git_scale rerun on bin B (w-git A-722 p3), BENCHMARKS entry (A/B + swap 38.83 ns).
- r79 built C = de49b6bd4 (bin/slates-C, bench line in). r80 (bg): waits for r75's ab.sh, then VARIANTS=C ab2.sh 3
  (CAP 1800) -> new ~/.cache/w-perf/ab/<ts>/results.tsv. Then BENCHMARKS.md: A x3, B x3, C x3 + swap 38.83 ns.
- Waiting on main: S4 slice 2 cut (c1/c2/c3, skip A-716 1c by re-holding head paths at rebuild).
- Seam answer to w-engine pushed (state 1fc0f6ebd), accepted by main. w-svn staging API on main (e9b70d6d4).
- S4 c1 LANDED 17aa54dd8 (svn_texts: hold/release per landed revision, rehold_head at recovery, HeadTexts source).
  Reads switch to HeadTexts + drop records' text bytes + drop fallback = c3 (one series; GAT refactor of SvnStores).
- NEXT: c2 (old text as svndiff delta vs successor in repo ContentStore before the green folds); BENCHMARKS on r80.
- S4 c2 LANDED 14215b0c3 (skip-delta records). main ruling: sink texts land as Stored{len} refs (w-svn), my c2 encoder
  becomes a background sliced deltify job on supersede (hooks stored_texts()/supersede() from w-svn). Fix records.rs:231
  `mut fresh` warning in next landing.
- Identity rule (main): cross-node identity = plain BLAKE3 of bytes; store root node-local. Note pushed state 2db786af6.
  IN PROGRESS (uncommitted, w-perf-a723): ContentStore objects/rooted alias maps, put_object/finish_object return BLAKE3,
  resolve() in every lookup + release cascade, root_of/root_id for old records (git replay same_name/alike compat);
  vcs 104/104; git/hg/svn/server suites running (bze1r0hhg). NEXT a3b: image lists + aliases (main: must survive restart
  for v3), restart red.
- A/B/C hg import DONE -> BENCHMARKS entry written (uncommitted): A 10.05 GB rec/23.9 GB RSS, B 4.66/10.1, C 1.30/10.7,
  C refused by snapshot slot after a spin. Sent to w-hg. Main's svn A/B (whole vs skip-delta vs FSFS) still owed.
- LANDED: identity rule 9010c5630; a3b 9b9d8dec6 (landed tree bf10a773a verified 189/189). Signalled main (now
  slates-72? sent there; slates-7a gone) to mark goal-93 steps complete; part itself NOT complete.
- OPEN (mine): background deltify job (supersede hook from w-svn), svn storage A/B (whole/skip-delta/FSFS, all N),
  c3 (drop records fallback), review w-svn's sliced exporter `load`, push_load/git_scale rerun (w-git A-722 p3).
- w-lint red (content-once test) passes at bf10a773a; asked main for w-lint's base.

## 2026-11-21 ~22:00 PST (main 01a20182's note, inbox/w-perf-from-main-01a20182-ssh-rekey.md)
- Landed today: 70dd82623 (sha1_ab, paced intake slices 406fa7f35), 2ab402b95 (HTTP fetch keepalive), 1a8859a3f (SSH
  fetch keepalive).
- CLOSED by A-842 (w-svn cc55404fa): c3 (records keep no text; fallback gone) and the background deltify job. Under the
  changeset ruling, svn deltas are derived, never stored.
- e0d79f557: already landed in adapted form as 406fa7f35 (70dd82623); nothing more lands. Its checks_bytes part stays
  with the held fan-out 2abe7cae3. The other held P commits stay held until goal 93's servers are complete and correct.
- NOW: the SSH edge's rekey write duplication (goal 93 C). Waiting on w-hg's written go
  (inbox/w-hg-from-w-perf-ssh-rekey-go.md); reading meanwhile.
- ~22:45 PST: STOOD DOWN from the SSH rekey write duplication (main 01a20182; inbox/w-perf-from-main-01a20182-rekey-closed.md).
  w-hg landed the fix as a3e673efc (`TcpStream::write_some`, red `vcs_ssh::tests::hg::a_rekey_during_a_blocked_write_sends_no_byte_twice`).
  My uncommitted slates-rt `TcpStream::write` and its test were dropped unlanded; nothing of mine is in vcs_ssh.
  Back on goal 93's reserve, no runs.

## 2026-11-22 ~05:10 PST: 84a (macOS p999, then Linux), main 01a20182's piece; stopped at main's §8 correction
- LANDED: 4a1686023 (docs only). The refining job's paced turns, two arms, were measured and rejected: dead even with
  main on one runner's interleaved rounds. BENCHMARKS "84a on macOS: the refining job's turns paced" holds both runs'
  tables (45006705328, 45010946191); GAPS 84a has a line.
- macOS read, stamped under TB (diag-measurer-w-perf-84a, never main):
  - No wait holds p999. Shard parks: 0-1 of ~16k a round waited >= 1 ms past their timeout. Client parks 0.9-1.2 ms:
    3-10 of ~73k. The client's wake has a median of 4-12 µs in the tails.
  - The slow classes:
    - submits parked behind their refinement (the job's yields plus the resumed run, all CPU);
    - lease_wait work-queue verbs (2.6% of requests, no single leg).
  - Round-to-round variance dominates. The macOS close needs more rounds a run, main's call.
- Linux read (runs 45017505026, 45018893846):
  - Kernel 7.0 azure, HZ=1000, PREEMPT_LAZY, RUN_TO_PARITY, base slice 2.1 ms.
  - A woken or runnable shard doesn't get its CPU against the spinners: arm kick -> run p50 920 µs; x86 queued 2.8-3.9 ms.
  - RLIMIT_RTPRIO is 0:0 on the stock runner account.
- Linux arm, under an administrator's RTPRIO 1:1 grant (sudo prlimit, both arms; the daemon asks nothing, R10):
  - B 21179849c, the shards in SCHED_RR (grant or skip): kick -> run 921 -> 8 µs (stamped run 45020845000). The tail
    moved to the client's time-share wake (2.5-3.0 ms). Plain A/B 45020495221: no starvation; the quiet path worse
    (p50 +10-35%, arm R9 p99 82 -> 111 µs).
  - D 69c483e8d: B plus the client's reply-wait park in RR (sched_getattr, exact restore, a typed refusal if refused,
    counted).
  - C 0a7e06c56: D with the shards spinning R9's floor alone at RR, floor spins counted.
  - Four-arm A/B: run 45023871879 (branch diag-measurer-w-perf-84a-linux-ab, A d2c6635a2). Mine to read.
- To LAND C (or D) if main's table says so: a clean branch from origin/main, cherry-picking d2c6635a2, 21179849c,
  69c483e8d and 0a7e06c56 only (never the diag workflow commits on that branch). Then focused tests (slates-rt and
  slates-machine round_robin, slates-ipc endpoint), fmt; design, GAPS and BENCHMARKS lines; claim an A-number.
- Rule (main 05:06 PST, correcting its own 05:05): an arm's interleaved design A/B is the agent's own to run and read
  (Ada, 2026-11-20: "make your agents do A|B testing"). Still main's: clippy, other platforms' lint checks, suites, a
  landing's confirming rounds, and the wall.
- ~08:30 PST: 84a Linux CLOSED as measured-and-rejected. LANDED 519fe5568 (docs only): BENCHMARKS "84a on Linux: the
  round-robin real-time class...", with the stamped run, the kernel facts, RTPRIO 0:0, and the four-arm tables
  (45036903025), plus a GAPS 84a line.
  - None of B, C', D' meets 1 ms. C' is best on conflict p99 and holds quiet and R9, but its accept p99 is
    0.94-2.6 ms and the spinners lose 20-27% of their throughput.
  - The remaining tail is the client's own time-share code waiting whole 2.1 ms slices (structural). Open as main's
    call: a less oversubscribed lane, or the bar re-stated for Linux.
  - No code landed. The arms are on origin/diag-measurer-w-perf-84a-linux-ab and origin/agents/w-perf-84a-arm-d2.
  - Lesson recorded: SCHED_RESET_ON_FORK can't be cleared unprivileged, so a temporary raise must not set it.
- 2026-11-22 ~13:15 PST: 84a macOS p999 NAMED, the doorbell arm measured, NOT landed. LANDED 185217879 (docs only):
  BENCHMARKS "84a on macOS: the doorbell thread under the time-constraint policy, measured, not landed".
  - Timed-only join (45065854565): the p999 tail landed on parked shards whose parks ended early (late, not lost).
  - Hop stamps (45067781801): the client rings within 2-8 µs, the doorbell thread wakes 0.15-12 ms later (max 17 ms),
    and the kick and run take tens of µs. 0 lost wakes. Linux (45067930278) has no bell signature.
  - Arm 6aa639211 (G222_BELL_TB, diag): rung -> woke is 4-8 µs, but p999 is under 1 ms in only 1 of 8 rounds in
    both arms. The p999 is bound by serve_loop polls of 4-15 ms ("task (long)"). Quiet accept p99 was worse in 5 of 8.
    Retry once the polls are bounded.
  - Running: 45071270749, serve_round's parts stamped as long serves by name. Next piece (main): fix that
    bounded-work bug, red first (a poll stays within its quantum under that load). Then Acknowledge, CreateWork,
    Destroy. Then retry the bell arm and re-measure Linux's p999. Watch item: a client descheduled 13 ms between push
    and announcement read (once).
- 2026-11-22 ~16:30 PST: 84a, two threads open, nothing landed since 185217879.
  - macOS p999: the serve_loop holds are the reply write's wake_one, 1-33 ms of on-CPU kernel time
    (os_sync_wake_by_address_any, SHARED). Runs 45072617323, 45072811313, 45074388808.
    - spindump (45082342692): 69 of 106 samples sit at one kernel PC, a spin. It's unsymbolicated (needs the 25G332 KDK).
    - Read: the VM's lock-holder preemption on the shared ulock. Probes 45078071137 and 45079961886 don't reproduce it.
    - Race probe 45086631612 is running. Main runs the bare-metal check from fffa0046d (diag-measurer-w-perf-84a-mac-tail).
    - The §3 long verbs went to codex-review (main, 2026-11-22).
  - Linux arm F (Ada: "fix it"): agents/w-perf-84a-arm-f b44f0904f on E. The client pins to its shard's CPU for each
    synchronous request; the region gains the shard's CPU word (layout version 5).
    - F_diag 9ad9d4cc9. The A/B is 45087231374 on diag-measurer-w-perf-84a-f-ab.
  - Worktrees: w-perf-diag and w-perf-armf. w-perf-land was removed (clean) to make room; re-add it to land.
- 2026-11-22 ~18:30 PST: LANDED A-867 (76bbf6ca8, merge 156e5ea30): a macOS client's synchronous park waits on its region's
  Mach semaphore, its send right carried with the region's fileport through mach_claim's keep and fetch.
  - A/B 45091701553: reply wakes >= 1 ms 3,001 -> 36; loaded p99 median accept 1,766 -> 976 µs, conflict 4,301 -> 1,363 µs.
  - Bare metal (main's Studio check) has no slow wake: the address-wake spin is the CI VM's.
  - Red first: the cross-process test failed while the semaphore was named in the header (KERN_INVALID_NAME).
  - Focused tests on macOS: ipc lib 80/80, rendezvous 16/16, completion_memory, rings, client 39/39.
  - Main's: clippy (macOS, Linux, Windows cross-lint for slates-ipc), xtask unsafe (slates-ipc 160 -> 167), and the
    confirming rounds on the landed code.
  - Arm F rejected and recorded (6bab42576). Arm G handed to main (agents/w-perf-84a-arm-g 674c030f5).
  - Next mine: init_shard unit 3 (boot's 2-68 ms slice).
- 2026-11-22 ~22:30 PST: LANDED 80412e446 (merge 794619d6a): a shard's start holds each heavy piece of its setup in a slice of
  its own.
  - The setup after the catalog's replay was one unit: 12-21 ms on CI macOS, 59-68 ms on the Studio.
  - What changed: RecoverySlices::piece_done (eight named pieces) and StartReport via Daemon::shard_start_reports; an
    attach opens its segment once (SparseObject::declare, opens_on_this_thread); UnitSet::whole fills words whole.
  - Red to green: 8 -> 1 heavy pieces in one slice (heaviest 9.0 -> 1.9 ms, the pool's segment); 2 -> 1 opens an attach.
  - For main: the CI boot lines on the landed code; clippy and the cross-lint for server, anchor and mem.
  - Pre-existing on this Mac: anchor a_table_past_the_old_exec_limit_reaches_the_successor_whole fails at HEAD too.
  - A-867's confirming rounds (main, 45104222730): no p99 difference on a fast runner; it stays landed on the slow
    runner's evidence.
  - Nothing left in my queue.
- 2026-11-22 ~23:30 PST: LANDED b1654ef67 (merge 8883ebfd1). A send into a full macOS hold channel waits for room within the
  caller's liveness budget; before, it failed ENOBUFS.
  - a_table_past_the_old_exec_limit (13 of 7,792 held) is green, anchor 33/33.
  - Added held unit tests 44/44.
  - Bug record docs/bugs/2026-11-22-a-full-macos-hold-channel-refused-holds-the-anchor-would-have-taken.md.
  - Siblings: none (every other pair is a stream or Linux seqpacket).
  - For main: clippy and the cross-lint for slates-anchor and slates-server, a Linux run of anchor and held.
  - Queue empty.
- 2026-11-23 ~00:30 PST:
  - ead8aee9a: the bug note says the full-table test never passed on macOS (A-462 ran lib tests only, no CI reached it).
  - G+E's shard regression named for main: naps keep the shard's EEVDF negative lag, because DELAY_ZERO clips only
    positive lag (kernel v7.0 fair.c).
  - LANDED 9ff6e401a (merge e4fb444ab), the nightly 45017186325's gates in my crates: heap::system reads no allocator
    under Miri; TSan skips the heap test; wire_order publishes ResolveConflict (101) and DestroyRepository (102).
  - Routed: client lone_daemon (a timing bound under TSan) and merge shuttle_green (Outcome::ContentUnread, A-760 p1).
  - Queue empty.
- 2026-11-23 ~01:30 PST: LANDED ea3240fd8: client lone_daemon's outstanding call is bounded by the driver's own look after
  the exit (A-523's doubling), not a reply deadline.
  - The bound predated A-523 by a day.
  - Red without TSan here too (27.19 s vs 24.16 s); now 4/4.
  - Design note to main: the async driver could watch Linux's departure socket.
  - The nightly-gates commit is 9ff6e401a (I first sent main b57a2dbaf by mistake).
  - Queue empty.
- 2026-11-23 ~03:00 PST:
  - Arm H's A/B read (run 45108777338). H loses loaded on both legs and is even quiet. My prediction was wrong: the
    client half alone carries most of G+E's regression.
  - LANDED 78c5c5b1f (merge c760bfc1e): BENCHMARKS "84a on Linux: naps on a thread's own timer" (G+E and H rejected,
    runs 45104143760 and 45108777338, main's arms) with the rtkit probe (run 45115263387: no RealtimeKit on either
    runner); one GAPS line.
  - LANDED 75a8e7df9 + 3d61fd9b3 (merge a744fc668): a request's ring.request span opens at its own slot read and ends
    at its reply's publication, before the wake (DaemonEnd::reply returns the reading; send_reply returns Sent).
    - Red first: a_requests_ring_span_lies_within_its_clients_own_time (server/tests/daemon.rs) failed on the Mac, a
      span 165 us before its request's publication; green after, and again after main's merge.
    - Bug record docs/bugs/2026-11-22-a-ring-span-outlasted-its-clients-wait.md.
  - For main: clippy and the cross-lint for slates-ipc and slates-server (DaemonEnd::reply now returns u64). The
    attribution's ring/outside split is good only for runs built after a744fc668.
  - Queue empty.
- 2026-11-23 ~05:00 PST: LANDED 0227ad029 (merge 0bc10f567), goal 93: the watchdog's beat allocates nothing.
  - LatenessTail is a fixed ring of A-474's hundred readings, its p99 a sorted stack copy; the beat refills its looks,
    windows and verdicts in place.
  - Red first: the_watchdogs_beat_allocates_nothing_once_it_runs (server/tests/watchdog_allocations.rs, a counting
    allocator on the thread named slates-watchdog): 82 idle and 81 under 71,073 requests over 20 beats on HEAD; now 0
    and 0, again after main's merge.
  - The ring's oracle against the old queue (watchdog lib tests 30/30). GAPS line under goal 93's memory entries.
  - My cargo fmt also dropped a stray blank line in vcs_store.rs that main carried.
  - For main: clippy for slates-server and slates-api (anchor.rs uses LatenessTail); hg_push_heap before and after.
  - Queue empty.
- 2026-11-23 ~07:00 PST:
  - LANDED 27ee14b45 (merge ec7522621): the watchdog's allocation figures as measured (4 a beat, ~1 KB by types,
    now 0); the 24% / 10-15 MB was hg_push_heap's sampler artifact (f14ea81bb). Main kept 0227ad029.
  - LANDED d2c7a6ca5: Windows long polls attributed.
    - slates_machine::own_cpu: QueryThreadCycleTime at a rate measured once a process (best of 8 spans of 1000 clock
      steps; 3.14 GHz on jupiter), warmed in Runtime::start_with_sized.
    - switches::voluntary_waits_now: every profiling read folds PERFORMANCE_DATA's WaitReasonBitMap into a count of
      reads that saw a wait other than WrQuantumEnd/DispatchInt/Preempted/YieldExecution/DeferredPreempt.
    - Red first on jupiter: the_platform_reads_a_kernel_sleep_blocked_and_a_spin_long read NoClock with main's
      account; green: sleep Blocked, spin Long, 291 ns a read. Linux (CachyOS 7.2.9) green, 210 ns a read.
    - Unsafe budget slates-machine 104 -> 105. GAPS: A-871's NoClock line closed.
  - For main: clippy and the Windows cross-lint for slates-machine and slates-rt; a jupiter round naming its long
    polls' holders.
  - Queue empty.
- 2026-11-23 ~10:30 PST: D'' for main's adacachy2 A/B, NOT landed: 71e7945fe on agents/w-perf-84a-linux-rr (on main's
  933ec74f8; B = 374ce0e8e).
  - A Linux client's reply wait holds SCHED_RR from its first park until it returns; restored once, exactly.
  - Red on adacachy2: a_reply_wait_holds_the_real_time_class_from_its_first_park_until_it_returns, 2 raises per wait
    with the per-park code, now 1, nice back exactly. machine and rt round_robin tests green there.
  - A-872 claimed (19e433784). Worktree w-perf-diag retired (clean, HEAD on origin's mac-tail branch); w-perf-rr made.
  - Also saved: Linux 7.3.3 fair.c reading in ~/.cache/w-perf/linux73-notes.md.
  - Waiting on: main's A/B of A, B, D'' (R9 provisioning p99, load throughput). Queue otherwise empty.
- 2026-11-23 ~11:30 PST: LANDED A-872, 015dd0f16 (arm B cherry-picked from main's 374ce0e8e) + 2e8ee75f7 (docs).
  - main's ruling on the adacachy2 A/B: B alone; D'' (71e7945fe, agents/w-perf-84a-linux-rr) measured, not taken.
  - rt round_robin test green where granted (adacachy2, adacachy), loud at RLIMIT_RTPRIO 0 (ulimit -r 0 on
    adacachy2), skipped loudly on the Mac.
  - Docs: §4.3 drivers, amendment A-872, GAPS (84a Linux: bare metal met), BENCHMARKS "84a on Linux bare metal" (A, B,
    D', D'', E; R9 median cost 12-20 -> 17-27 us).
  - Not run by me: clippy (Ada's §8; main's wall). Owed: main's confirming round on main.
  - Queue empty.
- 2026-11-23 ~15:00 PST (goal 93 memory term):
  - LANDED a472a4ca4: GAPS, A-872's RealtimeKit route parked (main's rulings recorded).
  - LANDED 5cc3f261b: crates/server/tests/hg_push_lifetimes.rs (#[ignore]d; sampled by site, x86_64 size class, life;
    SLATES_HG_PUSH_SOURCE=~/.cache/w-perf/hg-src, CARGO_PROFILE_DEV_OPT_LEVEL=2).
  - LANDED cf7c67662 (merge c9e130878): the store's TextCache in chunks of the mapped floor, the oldest given back
    whole; Store::make through two reused buffers; text_at still lends. Red/green tests/text_cache_heap.rs: 6,606,904
    live bytes grown -> 90,424. Push of Mercurial's history after: sub-floor >=1 s/live 4.18 GB -> 0.68 GB; live at end
    under floor 366 -> 189 MB; [128K, floor) churn 3.52 -> 2.72 GB.
  - Finding for main: the cache's bound still grows to the longest chain's bytes (no longer needed with the buffers):
    360 MB of mapped chunks held at the push's end.
  - Split with w-hg: intake::rebuilt, HgIndex::revision_text, Taker::file_base are w-hg's (C1).
  - Pushed once before rerunning after a merge that brought crates/mem/src/arena.rs; reran the store tests after: green.
- 2026-11-23 ~08:30 PST:
  - LANDED 0cd8ef36a + d0183b7c1 (merge 121dbf6b5): every hg append seals the index's tail when due through one
    HgIndex::insert; import's own seal gone (red: due after group 26 of 200; w-hg's three conditions). Plus the spare-
    chunk measurement (#[ignore]d): Mac 1 MiB chunk 240 us fresh vs 85 us kept; x86 not measured (adacachy run timed out
    building at 40 min).
  - REGRESSION found by main's arena-13 (CI 45193998198): b04cdef7f's for_reads(waiting) bound kept the distinct texts
    of hundreds of reads, 646 MB of chunks resident after push-all and idle.
  - LANDED cc95e92c4 (merge 67d3d866d): the cache holds the walks in flight, in whole chunks, plus one chunk; red 7.3 MB
    -> 1 MiB with room for 1,000 reads. Sampler strip fixed (::h + 16 hex, four frames).
  - Sent: w-shared inbox (image pages 22 MB); w-hg the revision_text frames (push::held::IndexHeld).
  - Owed: main's arena-14 on CI. Next per main: the content store's tables (3)(4); one rerun after w-hg's cut 3.
  - Worktree w-perf-rr removed (D'' on origin). Target dir was deleted by the disk cleanup.
- 2026-11-23 ~14:00 PST (session restarted; now slates-work-b9):
  - arena-14 (CI 45208924823) push-all killed the daemon on all legs: shard 0 spun >1 s in hg_push::segment. Cause:
    my seal 0cd8ef36a -- each seal a run, a push's fork never merges, so every new row's lookup walked every run.
  - LANDED 45de607e7: revert 2662ca69f; arena owner tags 79f9ae578 (mem.gauge.content.arena_<owner>_bytes/_asked);
    sampler container tags b582df491. Sent w-shared ChunkWindows numbers (216fbf7fa).
  - Next (main's ruling (a)): reland the seal with the push's runs merged a step at a time through index_upkeep's
    merge_step, size-tiered, run count bound in a Derived: line; red: runs walked per lookup under the bound over a
    long push, and one segment step within the quantum. Tell w-hg before touching crates/hg/src/index.rs.
  - Waiting: arena-15 (main) on 45de607e7.
- 2026-11-23 ~16:30 PST:
  - arena-15 (CI 45224166925): push-all OK; RSS 1,220 MB; vcs_windows 556,367,872 held for 131,425,429 window bytes
    (114,200 windows: page rounding); content_hold 77.6 MB; deferred 11.4 MB.
  - Seal reland moved to w-hg (design sent).
  - LANDED bbd4693c2 (merge 4fc8b519c): ChunkArena::alloc_asking; the chunk store asks the caller's raw length, so
    asked vs held names the rounding. Red: 16,384 asked of 16,384 for four 100-byte windows; now 400.
  - The 57k tagged run finished (~/.cache/w-perf/hg-lifetimes-split.log), for (3).
  - Next (main's order): (2) small-window slab in arena_windows.rs (w-shared's conditions a-f; main's: vcs only, a
    Derived: class line, red on N small windows' held bytes, read-back oracle through let-go/bring-back/purge); then
    (3) ContentStore::insert_new's 24 MB. Main runs arena-16 after (2).
- 2026-11-23 ~12:15 PST:
  - LANDED A-877, c1da780ec (merge 6bc368806): repository windows under a granule share one-granule slabs. Slots are
    never rewritten, a slab is freed with its last window via A-64's deferred free, and the block asks its live bytes
    (ChunkArena::reask). Piece v2 carries the slot, v1 refused OldVersion; gauges vcs_content.slabs/slab_freed_kept(_bytes).
    Red 3,276,800 -> <=245,760 bytes for 200 x 1,151 B windows at 16 KiB. Plus an oracle (let-go, bring-back, purge),
    a slab restart test, and the vfs volume-block test.
  - Possible flake for main: image_pages a_checkpoint_carries_many_entries... failed once at its pieces assert under
    load 70-80, then passed 4/4 on the same merge.
  - Sent: main the hash for arena-17; w-shared how conditions a-f are met.
  - Disk: deleted ~/.cache/w-perf-land-target.noindex (5.7 GiB) and old ~/.cache/w-perf logs (10.8 MiB) for kiln's reaper.
  - Next: the 57k hg_push_lifetimes rerun for w-hg's cuts (f02fa1a28, 9003d110e, e4cad14ad); then (3) insert_new.
- 2026-11-23 ~16:00 PST:
  - arena-17 (CI 45255642995) met A-877's bar: RSS after push-all 826 MB on x86 (arena-16 1,261 MB, -34.5%), arm64
    797 MB (-34.2%); vcs_windows 154 MB held for 121 MB asked (was 556 MB held).
  - LANDED faded469a (merge b939c3741): image_pages' checkpoint test judges its pages by the encoder's own page size.
    The page is the copy slice, which load shrinks (probe: 15,959 B -> 48 pieces, 2,048 B -> 386, a loaded run 2,256 B
    -> 354), and the old ENTRIES/10 failed under about 2.5 KB.
  - BUG of mine, FIXED: LANDED 41bf83bf0 (merge 0d9cc659c). A-877's read_piece refused a trimmed own-chunk window
    (used > its head block), so every window of a granule or more was lost at restart. Windows CI went red (w-win2's run
    45269168513); the Mac's 16 KiB granule hid it. Red: the restart test with a 2.5-page window refused 2, now 1.
    docs/bugs/2026-11-23-a-restart-lost-every-repository-window-whose-chunk-the-seal-trimmed.md (sweep inside). Diag
    for Windows: diag-measurer-w-perf-1 at 9f1ecd1bf, run 45289973863 (main pushed it).
  - Clippy findings in A-877's tests were fixed by main first (80ef30c1e).
  - Parked: (3) the window record, patch ~/.cache/w-perf/record-wip.patch + test_heap.rs.saved (371 -> 270 B a window,
    bound 192; ~600 KB in 4,000 puts still unplaced). Next: finish (3), then system_live's 230 MB by owner.
- 2026-11-23 ~17:30 PST:
  - Windows diag 45289973863 (diag-measurer-w-perf-1): with bug.patch 0 of 3 on both runners, with the fix 3 of 3 for
    three rounds, Windows clippy clean. 41bf83bf0 verified on Windows.
  - LANDED d821dc7a5 (merge 62b56b936), main's (3): a window's record keeps its identity, length, slot and slab key
    (56 B), and the slab keeps the placement. tests/window_records_heap.rs (own counting allocator): red 250 B a window,
    now 150, bound 192. doc(hidden) slates_server::chunk_window_storage for that test alone.
  - Lesson: a #[global_allocator] under the lib's tests changed memory_gauges' status test (it failed 4/4; the probe
    read carried_in_entry=1 and no manifest held). Counting allocators go in their own integration binaries.
  - Next (main's order): (1) the chunk record slab's segment, min(max_chunks, page) -> a page of records as TagStore
    does, red by heap count, AC-0.4 provisioning A/B via kiln; (2) the gauge test's placement dependence (GAPS OPEN);
    (3) system_live by owner.
- 2026-11-23 ~20:00 PST:
  - LANDED 16e3cd261: chunk record and tag tables grow a page of slots at a time (Slab::slots_a_page); a first chunk's
    heap 2,228,320 -> 8,800 B. Main's r509 A/B: neutral (provision p50/p99, vfs_bench create/write rows).
  - LANDED 8918cc8d0: the memory status test waits for its checkpoint (taken in turns when it outgrows the step's
    measured quantum; the cause was checkpoint timing, not placement). Red pins in-turns via hold_pause_at.
  - LANDED 9ec97f9b1: provision_bench reports refusals and fails at its end; the daemon logs the first refusal its own
    available covers, with the pool's side (new ChunkArena::room_lost). Run request at 80fbd5249 sent (r509's
    BudgetExceeded { available: 33945026560 }; hypothesis: make_room's all-or-nothing claims lose races).
  - AC-2.1 at 23 shards: never met on the M3 Ultra Studio (2026-11-18 rows 200-324 us); r509's 88-95 us is the best.
  - system_live by owner sent from the 57k sampler (pre-cuts): greens 57.5 MB, hg index tables 56.8, content entries
    25.8, window records 22.1, image pages 20.2. Asked main who runs the fresh 57k sampler at 80fbd5249.
- 2026-11-23 ~21:20 PST:
  - LANDED 79d4e0814: provision_bench's spinning_1_own_shard form. r590 split: at 23 shards own-shard p50 8 us (hop
    takes p50 27 -> 8), p99 65-69 us whose tail is the client part (45-70 us, often unparked); 2 shards p99 29-31.
  - LANDED 80b09c3f6 + 4185474ca: the pool's claim passes a refused extent map to the next candidate (r578's
    BudgetExceeded with 33.9 GB available; red room_lost 1 -> 0), and logs the first refused map's errno once.
    main's r633 reruns provision_bench (refusal count the gate).
  - LANDED e16be6d81: the tail's client-part halves (parked/unparked) and the darwin role + client QoS at start.
  - system_live by owner from main's r583 sent: greens 58.2 MB (make_mapped), index tables as content-store Here
    tables 41.0, entries 25.5, image pages 20.5, window records 11.5 (was 22.1).
  - Waiting on: r633 (refusals), the AC-2.1 run at e16be6d81.
- 2026-11-25 ~02:30 PST:
  - Earlier this session: LANDED the read-path cold trigger (read_backs, homes' pinned read; e6710411a P7; 084ffb65d
    svn landing stage counters; f57e255d7 git re-bring test). Reviewed w-hg's push pins (7ad0c7931): asked for the
    count-out at the let-go, not at take_segment; main replaced it with the content store's unlanded rule (B), which I
    reviewed OK (asks: count windows away at pin, refuse NotHeld on an empty pin, document unpin-before-release).
  - LANDED 7c0ea35a1: Store::text_whole; the owner's batch of a fetch's texts no longer leaves walks in flight in the
    text cache (main's 15b4f1061 57k clone: 4,792 live chunks, 5.07 GB, after it). Red text_cache_heap
    a_text_read_whole_leaves_no_walk_in_flight 6,291,456 -> 1,048,576. Also crates/server/tests/hg_fetch_heap.rs (live
    heap by site at push end, clone peak, clone end; ignored).
  - Left (in order): (1) the batch bound (LogTexts::ask_batch by room.left(); the system allocator's 5.25 GB) -- main's
    call asked: a window a batch (~57k requests) or the mapped floor (~15k); (2) the 6 GB baseline at 57k with the
    sampler (command sent to main); (3) the P7 flush cut (w-svn passed it; their two requirements recorded: every land
    path's last batch before an acknowledgement durable, and the tail's let-go waits for the durable flush; oracle
    crashes after a non-durable batch's tail).
- 2026-11-25 ~05:00 PST:
  - LANDED d3057763e (fffd95f79 + merges): a fetch's batch of let-go log texts holds a step's copy budget
    (Store::text_bytes_a_step = copy_slice_bytes; ask_batch asks min(room, step)); the owner copies at most a step a
    request, a text past it in slices (StoreHandle/Store::text_slice; the cache's read takes its reach). Reds: hg
    a_fetchs_wants_of_let_go_texts_hold_a_steps_bytes, server a_text_past_a_step_is_copied_a_step_a_request, store
    a_text_read_in_slices_past_a_piece_leaves_no_walk_in_flight. Counter vcs_store.hg_text_copied_most_bytes.
  - Reviewed (B) (w-hg, landed 123d8c280): OK, take_made's unpin-before-landing gap accepted (no reader in it).
  - Left: main measures what_holds at d3057763e (57k); owed: replays' base asks one request a want (answer_wants_over,
    vcs_store.rs callers), the 418 GB fresh-page churn split; next piece: the P7 flush cut (w-svn's two requirements).
- 2026-11-25 ~06:30 PST:
  - LANDED 0e1c1c399: a replay's base asks (answer_wants_over; recovery's and rebuild's) hold the fetch's step, each
    caller passing its shard's text_bytes_a_step; counted as a fetch's. Red a_replays_ask_past_a_step_is_copied_a_step_a_request.
  - w-hg reviewed d3057763e OK (notes folded into GAPS and the commit).
  - Found at main (not mine): store_tests a_subversion_restart_replays_a_named_text_with_one_released_window fails 3/3,
    let_go_landed Err(Unlanded) at store_tests.rs:1363 after a55d7cfa6 -- sent to w-svn and main.
  - Next: the P7 flush cut (staging.rs; w-svn's two requirements; A-130 ordering; crash-at-every-step oracle).
- 2026-11-25 ~09:30 PST:
  - LANDED 93d7dca13: P7's batch bound rent or buy, clamp(F x M, U, max(U, R/2)) (F the least durable landing the
    shard timed; M the profile's memcpy; U the store unit; R vcs_share::room), logged per import. Reds: batches fall
    with F x M (8 -> 3), the room caps (4 vs 1); oracle a_cut_import_killed_at_every_stage_of_a_batch_recovers_old_or_new
    at one unit and derived. w-svn reviewed (both points taken). Main's release A/B owed.
  - LANDED 3a2561406 (in 93d7dca13): hg_fetch_heap names sites by the frames' crates/ files (line-tables builds).
  - main's what_holds at d3057763e: the 57k clone added 27 MiB (was 5.7-6.0 GB, 10.4 GB at 15b4f1061).
  - Next (main's order): the churn by site -- 64 GB of system allocation churn, 418 GB of fresh mapped pages.
- 2026-11-25 ~12:00 PST:
  - LANDED 476cbb69c: P7's F is the store's own sync_data (Located::flush_ns, owner::take_landed_flush_ns), red
    an_imports_durable_flush_is_the_stores_own_not_its_await (46 s from the await under a hog; 6.68 ms now); the
    cut-import oracle pins F at the derived bound (one cut across its kills). Focused svn 105/105 on the landed tree
    (rerun after a merge I pushed before rerunning -- my slip, reported).
  - Next: the churn by site (64 GB of system allocation churn, 418 GB fresh mapped pages), with the fixed sampler.
- 2026-11-25 ~13:30 PST:
  - LANDED b5502db85: hg_fetch_heap tallies churn by site (system and mapped paths, push and clone apart; dependency
    frames kept). At 2,000 changesets (debug): the push's 1.75 GB system churn ~65% the shard image's publications
    (image_cut, encode_page, publish_checkpoint, family_entries, vcs_away_bytes, aways overlay); the clone's 0.73 GB its
    texts made and sent whole; mapped churn the text cache's chunks.
  - Hypothesis (unmeasured at scale): A-870's family pages, keyed by identity range, are all dirtied by let-goes spread
    over the hash space, so each publication re-encodes (and the checkpoint copies) every away page: churn ~ history x
    publications. Asked main for the 57k run of what_holds (prints churn by site); waiting on it before any cut.
- 2026-11-25 ~15:30 PST:
  - (a) read side COMMITTED locally (not landed; w-shared reviewing /Users/adalundhe/.cache/w-perf-logs/image-read-side.diff):
    EntryBytes inline entries + the encoder's lent read buffer; vcs_store.image.read_allocated_bytes; red
    a_re_encoded_page_allocates_no_more_than_it_encodes 557,456 -> 217,296 B for 306,607 encoded. 13/13.
  - (a) second half (page bytes to delta/checkpoint without a copy) needs a vfs API change (HeldPieceRef in
    checkpoint_log/recover) or a move-out/restore in the server: asked main which, and the vfs owner.
  - P7 run 3's 88.6 s explained to main: the await-F read 5.83 s, B 5.7 GB, the history one batch.
  - Waiting: w-shared's review; main's answer on the hand-off; main's 57k churn run (then (b)).
- 2026-11-25 ~18:00 PST:
  - LANDED 9e213f94f: A-870 publication copies cut, both halves (main's (a), w-shared reviewed): EntryBytes + lent
    read buffer (557,456 -> 229,392 B allocated for 306,607 encoded; scratch-cap red 4,096 -> 32), and vfs HeldPieceRef
    so a delta and a checkpoint encode the encoder's pages borrowed (golden vector; check_publication green).
  - Next: (b) the Aways family keyed by let-go order -- a design, after main's 57k churn-by-site numbers.
- 2026-11-25 ~20:30 PST:
  - LANDED ac8fa0cf0 (in 2b977b986): an import's batch tail gives the content arena's resident free past its bound
    back (ChunkArena::purge_past); main's 4th P7 arm: recorded resident free within B, but arena_free above B from
    deferred last-batch frees and free space the purge can't see (kept-short runs or grown regions' pre-faulted space).
  - LANDED 8cafe5fe9: flush test judged against its own await (was flaky at 4 threads); purge counters printed;
    A-742 design status; merge with main's lint split of Staging::land.
  - Waiting: main's rerun of the 4th arm with purged_kept_short_bytes; then the churn ruling's next cut (the push's
    make_chain keep, 80.9% of its mapped churn; the owner's serve), leaving the clone's hg sites to w-hg's step 3.
- 2026-11-25 ~22:00 PST:
  - LANDED 2e85f9d61: arena resident-free count = what regions record (remove_region, settle drift); oracle through
    growth/shrink (red step 59); storage test's settled second reading.
  - LANDED 2a4cf8846: kept-short runs stay recorded (red: second purge gave back nothing).
  - Next: (b) of the churn ruling: the push's make_chain keep (TextCache::keep's chunks, 80.9% of the push's mapped
    churn at 57k) and the owner's serve (15.3% of the clone's system churn); the clone's hg sites wait for w-hg step 3.
- 2026-11-25 ~23:00 PST:
  - LANDED b4aa00ef8: the idle purge walks nothing while no recorded run reaches the discard size (purge_owed,
    UnitSet::run_reaches); red an_idle_purge_walks_nothing_while_no_recorded_run_reaches_the_discard_size.
  - Next: (b) of the churn ruling: TextCache::keep's chunk churn under make_chain (80.9% of the 57k push's mapped
    churn) and the owner's serve (15.3% of the clone's system churn).
- 2026-11-26 ~21:45 PST:
  - LANDED 4d7f5cecf (ec62ee78c): A-926's give-back regression. A dead range is now given back up to the content
    object's page boundary, within its memory, and an empty range stays empty. Red: a one-page slice gave back 0 bytes on
    main and gives back 16,384 with the fix. `returned_after_idle` is bounded. The boot test takes its memory as written
    whole through `take_recovery_memory_as_written_whole`, which only the test-support feature (or cfg(test)) compiles;
    `cargo tree -p slates-cli -e features --edges normal` shows 0 test-support lines.
  - LANDED d295fc3ca (73ecf09d7): A-926 part 2. The segment's log ring and snapshot slots keep marks, and A-746's
    give-back runs on them: footprint 98 to 4 MiB. Focused runs: the anchor, mem, db record, segment_marks and
    segment_give_back_footprint tests; the server's give_back, content_ranges and idle_sweep unit tests; the whole
    recovery target (64 passed, 2 ignored).
  - OWED to main: the Linux RSS reading of the released ring (A-746's GAPS line).
  - Next: my share of the allow-list (vcs_store/tests 16, paths/tests 11, commits/tests 8, index_upkeep 2,
    named_objects 1), then the Aways append rule, then the 35.7 MB keep rows.
- 2026-11-26 ~23:30 PST:
  - LANDED 7e5615934 (13e4f0baf): A-930, the Aways append rule. A page changed only past its committed piece's last
    coordinate appends to the piece, and its split copies the piece's entries. Red: 600 let-goes published one at a
    time encoded 2,588,710 Aways bytes for 46,275 appended; now 46,300 (main's bound: appended plus a page). The
    oracle holds the image to the shard's entries, each piece byte for byte a whole encoding. A-923's 20 let-go test
    went from 8,639 to 1,555. GAPS: A-746's Linux RSS from main's diag run 45946142955.
  - Focused runs: image_pages (17), content_holder/image/publish (46 after the merge), the two restart-over-old-image
    tests.
  - OWED: the windows family's removal as a cut of the committed piece (28.5% of the 57k image); main's in-place 57k
    rerun for the after, with its publication count and page.
  - Next: the 35.7 MB keep rows, after main's in-place rerun.
- 2026-11-27 ~01:00 PST:
  - LANDED c207c9f81 (4b731fb7a): A-930 part 2. A window let go is a cut of its committed piece: the encoder keeps
    every coordinate a page's changes lie at, reads each committed entry's coordinate back from its key and bytes
    (content_holder::entry_coordinate), and copies the unchanged runs. Red, on main's code: 60 let-goes over 300 kept
    windows, one publication each, encoded 266,160 windows bytes; 0 now, the family 31,535 to 25,235. The same oracle
    as part 1; part 1's 46,300 unchanged. Focused: content_holder/image/publish plus the restart tests, 47 passed after
    a clean rebuild and again after the last merge.
  - Process: a red run in w-perf-fix on my target made w-perf-land's next run reuse that binary (and later a newer
    slates-db); fixed by cleaning every workspace crate from my target and rebuilding. Memory note updated.
  - OWED: main's in-place 57k rerun (publication count and page for the 43.1 MB check).
  - Next: the 35.7 MB keep rows, after that rerun.
- 2026-11-27 ~00:30 PST:
  - Main's 57k rerun at c207c9f81: Aways 43.1 to 19.1 MB, windows 21.2 to 12.2 MB, but the image's encoded_bytes 74.3
    to 295.6 MB. The 263.9 MB in no family was A-930's committed-piece copies, counted as encoding (test scale: the
    Aways red's 600 cuts encoded 160,860 bytes and copied 5,326,728).
  - LANDED ca78de951 (0df761bc4): encoded_bytes is encoding plus split reads again; copied_bytes and page_bytes are new;
    what_holds prints every vcs_store.image.* row. Focused tests: 49 passed.
  - Waiting on main: the 57k rerun with these counters, then its ruling: (a) carry a piece in parts, which takes the
    copy out, or (b) fewer cuts, its guess. Then the make_chain keep rows (36.0 MB live after the push, texts.rs:1607).
- 2026-11-27 00:23 PST (279688c64's commit time; first stamped ~03:00 in error):
  - LANDED 279688c64 (1ae227e91): the text cache's index counts against its bound (INDEX_ENTRY_BYTES, 97 B a text)
    and shrinks after it (INDEX_SLACK); gauge mem.gauge.store.text_cache_index_bytes. The 35.7 MB keep row was the
    index (tiny texts and refresh entries per 1 MiB chunk). Red: 100,000 texts of 8 B read twice grew the heap
    12,304,632 B against a 1 MiB bound; now 131,872.
  - LANDED 279688c64 (6d2f9bcd3, alone): what_holds prints vcs_store.homes.* beside vcs_store.image.*.
  - Main's ruling (b) reworded: persistence before reply stands; the cadence rule waits on the 57k rerun's
    published_for_ticket (about 1: a byte rule for cuts nobody waits on, plus a cut a ticket asks for and one at idle;
    near 17,745: fold the other waits under A-929's barrier).
  - Waiting on main: that rerun.
- 2026-11-27 00:57 PST (5ce8817dc's commit time; first stamped ~04:30 in error):
  - LANDED 5ce8817dc (8e16d1f39): Windows CI red (run 45948476737) on a_one_page_give_back_...: the test asserted the
    bytes the OS took, 0 on Windows' section views. It now holds what is asked on every platform: whole pages asked
    back (new counter recovery.asked_bytes), nothing left dead. Red with the rounding out: 0 asked. MacBook: 16,384.
  - Waiting on main: its Windows diag run of the tip; its third 57k churn (published_for_ticket, cuts, the text-cache
    index gauge) and the (i)/(ii) cadence ruling.
- 2026-11-27 03:12  (f925f47d4's commit time; written 2026-11-27 03:28 PST):
  - LANDED f925f47d4 (8784d9d76): hg's bring_in asks a manifest base again once when a landing lets a row above its
    asked let-go link go between the ask and its use (Base::Asked::again; vcs.hg.push_log_texts_reasked). Red: the
    landing-cadence harness (a_pushs_logs_taken_while_its_segments_land_..., pushed_landing_every) refused
    UnknownDeltaBase landing every 2 steps; now every cadence 2-16 taken, 6 to 41 re-asks. w-hg noted (1a730cb13).
  - Found hunting main's 57k intake hang; whether it is that hang: open (main's hang control, sampled runs).
  - Waiting on main: the hang control's samples; the third churn's (i)/(ii) reading; the Windows diag's test lanes.
- 2026-11-27 04:19  (f9b86eb34's commit time; written 2026-11-27 04:23 PST):
  - LANDED f9b86eb34 (e07512e2b): main's 57k hg push intake hang. FileBase::stored framed a file base through
    ContentStore::windows, which stops at an away window, so a base whose metadata block was let go read framed short
    and long in bytes; the bring-back never refreshed patched.base, so it was asked two asks a slice forever. Fixed:
    FileBase::Stored::whole, asked before read, rebuilt after bring-back, asked twice at most (base_store_reasked).
    Red: 16 steps 11 asks at its derived bound before (9,995 at 10,000), 12 steps one ask now. Bug record in the commit.
  - Waiting on main: its 57k runs on the tip (base_store_reads moving, no hang); the ContentStore::windows siblings'
    ruling; then the image cut cadence, rule (ii).
- 2026-11-27 06:04  (20d344f83's commit time; written 2026-11-27 06:10 PST):
  - LANDED 20d344f83: 41bc4bbf0 (Windows give-back red: the content slice laid in whole pages, LAYOUT_VERSION 21, a
    dead memory's top end on a page inside it; the give-back test asserts the platform layout's whole pages, 32,768
    of 32,768) and 11168fab3 (ContentStore::windows yields a typed miss; every reader refuses or answers none; reds at
    the store, blame and git's tree). Owners noted (74b30917a). GAPS calls the 57k hang fixed (main's 6 of 6).
  - Next: A-930's byte rule (main's ruling (ii): a byte rule for cuts nobody waits on, a cut a ticket asks for, one at
    idle). Waiting on main: the Windows lanes on this tip.
- 2026-11-27 07:49  (81950e77c's commit time; written 2026-11-27 07:58 PST):
  - LANDED 81950e77c (7acfd685c): A-930 part 3, the cadence (main's ruling (ii), the held term kept at 07:19). A cut
    nobody waits on is due once the bytes changed plus the arena's held frees come to its cost; a ticket's wait and
    idle ask. Reds: 300 cuts / 2,804,085 B before, 2 / 161,862 B now; 40 granule let-goes held 163,840 B with no cut
    before idle without the held term, at most 24,576 B (cost 26,885+) with it. Gauge
    vcs_store.image.held_deferred_peak_bytes. Recovery target: 3 failed in the parallel run at load 27, all 3 passed
    alone; told main.
  - Waiting on main: its 57k rerun at the tip (cuts, copied, held peak, wall); the Windows lanes on
    a_one_page_give_back; the arm64 idle_sweep red at the tip (work it only if it reproduces there).
- 2026-11-27 13:17  (ace3d298d's commit time; written 2026-11-27 13:42 PST):
  - LANDED ace3d298d (d4e851d61): t_c1's fix. A recovery's map remake hashed a head file through a window restored let
    go: refused since 11168fab3 (silently), the file freed; before, a wrong tree. Now brought back from the green's
    bytes (put_object_whole) and let go again at its number. Reds: (empty store, refused 1, no tree) at main's tip;
    tree sha1:ad92c4a1 vs sha1:892a5d84 with the old short hash. Bug record and GAPS (live whole builds OPEN; the
    stop's owed publication OPEN by reading, patch in ~/.local/state/w-perf/patches).
  - Next: folding proptest (StateLogs mark toggle), then the arm64 idle_sweep, then the cadence re-land.
- 2026-11-27 15:02  (ce47f3dcc's commit time; written 2026-11-27 15:11 PST):
  - LANDED ce47f3dcc (43a8563a2): the held-delta fold's proptest. StateLogs' change mark toggled at a let-go, so a
    part the checkpoint carried, let go, held again at its position and let go again kept its piece. The mark now
    records whether the last publication carried the position. Test seeded (daemon.proptest-regressions). Told
    w-shared (slates-work-fb) to merge it into (C); the generator's floor start is theirs with (C).
  - Next: the arm64 idle_sweep red (a_pass_cut_short_at_each_start_settles_in_that_pass_at_the_shards_idle_points),
    then the cadence re-land, then a red for the live whole builds' let-go sibling.
- 2026-11-27 15:27  (5fe9d8d0e's commit time; written 2026-11-27 15:28 PST):
  - LANDED 5fe9d8d0e (af5c46827): the idle_sweep cut-pass test's host premises (TSan's one-step give-back, arm64's
    second cut). It asserts left > 0 and resumed == left. Proof is main's next diag on TSan and windows-11-arm.
  - Next: the cadence re-land (A-930 part 3, plan (a): every publish_shard asks; the byte rule gates only the catch-up's
    chain; image_retry_owed drains first; reds (i)-(iv), (i) at w-svn's level too), then the live whole builds' red.
- 2026-11-27 16:41 PST (written then):
  - LANDED 791ea60c5: revert of 43a8563a2's mark rule (main's a914 bisect; (C)'s floor kept; the proptest stays seeded
    and passes under the floor). Suspected mechanism in GAPS, OWED to w-shared with a red.
  - BUILT, not on main: the cadence re-land under plan (a), agents/w-perf-cadence at 8974631df (77c2b23d4 over
    791ea60c5). Every publish_shard asks; the catch-up's publication does not (publish_shard_unasked); the sweep
    drains first, begins a due cut while busy, asks once idle. Four reds, each checked against what it guards; chain
    132 cuts / 1,884,475 B against 2 / 171,629 B. Focused 68 on the merge.
  - Waiting on main: the 57k round with samplers on that tip; it lands only if clean.
- 2026-11-27 17:55 PST (written then):
  - BUILT, not on main: the held-peak fix on agents/w-perf-cadence at 1361cd1b6 (4306b0673). The 57k round on
    8974631df was 3 of 3 good at 104-124 s but held 357,847,040 bytes: the sweep looked once an interval. Now a drain
    sets a look (the waiting cut's cost or twice the held frees) and every borrow's close brings the pass forward to
    now past it; a look a doubling at most. Reds: the early look and its doubling twin. Focused 71 on the merge.
  - Waiting on main: the 57k rerun with samplers (target: held peak well under 149 MB on all 3 runs).
- 2026-11-27 19:28 PST (written then):
  - BUILT, not on main: agents/w-perf-cadence at a6477ec16 (c36989701). The 57k on 4a281d25b put each run's held
    peak in one borrow: hg_push.rs:3342's give-back of a landed segment's held set (264.5 MB). It is now let go a
    slice a turn (let_go_sliced_then_release), each slice stopping at a copy slice of bytes; git's slices bounded too.
    Red: give-back borrow 1,048,576 B before, 0 now. Site 3's borrow line reads the arena and the process.
    Focused: server 119, fleet 3 (holder, a908 pair), slates-git 634.
  - Next: site 2 (taking.slice's 42 MB, its own byte budget). Waiting on main's 57k round on a6477ec16.
- 2026-11-27 20:37 PST (written then):
  - BUILT, not on main: agents/w-perf-cadence at 34b654b01. The planning log (1f0b26651: arena and content census at
    a push planning's four points) and site 1's last whole drop: landed_segment let a segment's texts go whole in the
    landing's borrow; now the push lets them go a copy slice a borrow (segment_let_go, let_go_landed_slice), the
    commit's turns bounded by bytes too. Red: 4,194,304 B in one slice before, 262,144 now. Focused 132.
  - Waiting on main: the 57k on 1f0b26651 (planning lines). Open: site 2 (taking.slice), record_turn (3309), the
    clone (hg_view.rs:68), the planning's working set, then the uncapture with a naming proof.
- 2026-11-27 21:38 PST (written then):
  - FOUND: the held peaks "in one borrow" were window chunks held for an in-flight cut (ChunkWindows::held_for_cut),
    owed at its commit, freed at the next lend by whatever borrow lent, then arena-deferred; the planning held nothing
    (main's four points, 1f0b26651). BUILT, not on main: agents/w-perf-cadence at 864cb01c4, one held gauge
    (content_holder::held_now) read by the cadence, the look and the borrow line; red 163,840 B held vs 0 before.
  - Step 2 (catch-up spends the held excess a wake) written, red not trustworthy yet (a 2-page cut lasted 4 wakes;
    the old-slice red tripped the watchdog): patch at ~/.local/state/w-perf/patches/step2-catch-up-excess.patch.
  - Waiting on main: its call on running the 57k on 864cb01c4 first. Then site 2's delta scene, then (ii).
- 2026-11-27 21:59 PST (written then):
  - BUILT, not on main: agents/w-perf-cadence-step2 at 7762cf2a8 (step 2: a catch-up wake spends the held frees past
    what its cut has left). Test switch dropped per main's 21:45 ruling; red run on the reverted rule (2,887,680 B
    held over 15 wakes) against green (389,120 over 5). Focused 117.
  - Waiting on main: the 57k on 864cb01c4 (true held gauge), table about 22:30; then whether step 2 lands.
- 2026-11-27 22:34 PST (written then):
  - Main's 57k on 864cb01c4 (true held gauge): peak 224-418 MB, cuts up 3-35x, copied up to 969.5 MB; every line over
    100 MB "cut in flight true". So step 2 is needed. BUILT, not on main: agents/w-perf-cadence at d475c91fd (step 2
    7762cf2a8 + the delta fixture 0f81d5f93, merged with main). Focused 144.
  - Site 2's held-bound scene dropped (red-check failed by a hang, not at the bound); the delta fixture kept with a lean
    functional test. let_go_landed test-only.
  - Next: the intake-slice reading by stage (separate branch), then (ii) the naming proof. due() narrowing waits for
    main's table on d475c91fd.
- 2026-11-27 22:49 PST (written then):
  - BUILT, not on main: agents/w-perf-slice-reading at ea1898ac5 (on d475c91fd): an intake slice's frees into held by
    stage, a line a doubling (Intake::stage_kind read-only, w-hg noted). Focused server 90, hg 43.
  - Waiting on main: the 57k on d475c91fd (about 23:05). Next: (ii), the naming proof with the arena oracle.
- 2026-11-27 23:13 PST (written then):
  - BUILT, not on main: agents/w-perf-naming at 5c699423d (on ea1898ac5): (ii) part 1, the oracle checks every block
    an image names stays in the arena's held runs. Red on a no-hold copy: 32 findings at step 104; the old reuse check
    found 0 there.
  - Main's 23:11 57k on d475c91fd: step 2 left the peak unmoved (382 MB). The cadence stays on its branch.
  - Asked main: a reading of the borrow frees' share sealed since the latest cut began (the uncapture's reach).
- 2026-11-27 23:45 PST (written then):
  - BUILT, not on main: agents/w-perf-slice-reading at 3d24ec5b3: the held frees of slabs sealed since the latest
    cut began (fresh_held), read on the borrow and intake-slice lines. Main's 57k on it started 23:33.
  - BUILT, red, tests only: agents/w-perf-uncapture at f664eb84c: the oracle asserts no fresh free is held (327,680 B
    now). The uncapture (Buddy::free_unnamed) waits for the 57k's F-of-N share.
- 2026-11-28 01:09 PST (written then):
  - Uncapture measured and rejected (main's 57k on 3d24ec5b3: F 0 at every large borrow). Part 2's red kept on
    agents/w-perf-uncapture as a record.
  - BUILT, not on main: agents/w-perf-held-bytes at 0ecf4882f (on 3d24ec5b3): the gauge counts a trimmed chunk's
    every piece (red 32,768 vs 49,152), the borrow line's held split, and the catch-up state at each held doubling at
    a borrow's end. Main runs the 57k on it, two runs loaded on purpose.
  - Worktrees: w-perf-held (current) and w-perf-land share my target; check "Compiling slates-server" on a switch.
- 2026-11-28 03:32 PST (written then):
  - WITHDRAWN: "no drain ran on shard 0 from 313 MB to 3.68 GB" (run 1, 57k on 3d24ec5b3), and with it "nothing
    turned the cut". It was the silence of a doubling line that compared against a max every reading moved, so it
    says nothing about drains. What stands: 918 encode turns against run 3's 33,300, and one cut holding 3.68 GB.
  - BUILT, not on main: agents/w-perf-held-bytes at 27691e4d2 (main's 1db147761 merged in):
    - (A) a borrow whose frees pass what the cut in flight has left pays one catch-up slice at its end. Red: 2,097,152
      held against 800,290, the cut never ending. Green: 425,984. The lent case is paid at the outer borrow's end.
    - The doubling lines log at twice their own last mark (red (1, 1), green (12, 12)).
    - Focused slates-server set, 105 passing.
  - Next: the retention charge (held frees trued up to held_now at each borrow's end), red first.
- 2026-11-28 04:39 PST (written then):
  - BUILT, not on main: agents/w-perf-admission at dfbd22d11 (on 27691e4d2): held frees charged against admission
    (reserve, trued up to held_now at borrow ends and lends), and seal's pool growth by make_room's rule (growth room
    = claimable less debt; absorb_debt at hand-back). Reds: put kept / grown 262,144 past the debt, both scenes.
    Focused 107 + admission-named 95.
  - agents/w-perf-held-bytes stays at 27691e4d2 for main's queued 57k.
- 2026-11-28 12:09 PST (written then):
  - LANDED on main 353b0e46a: the held-bytes stack (cadence steps 1-2, readings, gauge fix, split, catch-up reading,
    (A) borrow_closed, the print fix). Main's 57k: held peak at most 1.11 GB against 4.70 GB, resident 853-873 MB.
  - LANDED on main 6e38c7e09: a_stretched_cut a borrow a step, sized by the configured slice x16, each step's CPU
    under a quarter of the watchdog window. Red 3,504 ms against 3,493 (exit 4); green 62.6 ms.
  - Admission (agents/w-perf-admission) merged onto 6e38c7e09, focused rerun running; then main's 57k.
  - read_backs "Under a read" doc: w-git's text approved with the pins' bound; landed in 0249bd601.
