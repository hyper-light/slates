# w-interop -- progress (UI goal 93: interop with stock git, hg and svn clients proven)

Role: implementer (w-interop), supervisor "slates-7a". Rules: relaunch-2026-11-19.md + briefs/common.md + briefs/w-interop.md.
Studio = kiln runner adas-mac-studio.local-2 (`kiln run -q --on adas-mac-studio.local-2 --no-sync -- "<script>"`),
CARGO_TARGET_DIR ~/.cache/w-interop-target, clone ~/.cache/w-interop/src (delete at END). Scratch ~/slates-work/w-interop-scratch.

## Piece 1: git over SSH (git_interop.rs stock_git_clones_pushes_and_fetches_over_the_ssh_edge un-ignored) -- 2026-11-20 ~04:05Z
- Took over predecessor's uncommitted draft in ~/slates-work/g299-sshinterop (branch agents/g299-ssh-interop, at main
  b63f8a05d): ssh_edge_of (port + fingerprint from the daemon line), known_hosts via ssh-keyscan checked by ssh-keygen -l,
  StrictHostKeyChecking=yes. Committed 43c86824e, pushed as agents/w-interop-git-ssh.
- Run 1 (Studio, focused git_interop + fmt): cut off by the 04:06Z shutdown (signal 15) after fmt clean.
- Run 2 (relaunched agent, 04:10Z): kiln MCP r1 on d1323898 (same script as run1.sh), running.
- Run 2 r1 green: git_interop 5 passed 0 ignored; SSH leg alone 1/1 in 7.4 s, no skip; fmt clean.
- LANDED a0175d10b on main (2026-11-20 04:20Z): test + GAPS lines 433/708. Worktree g299-sshinterop removed.

## Piece 2: hg clone over ssh:// beside g083's stock-hg tests in crates/cli/tests/cli.rs -- started 04:20Z
- Worktree ~/slates-work/w-interop-git-ssh-land (reused for piece 2 on a new branch).
- No CLI import verb exists (ImportRepository has no client), and pushes wait on A-696, so the clone is of an empty
  repository: new test stock_hg_clones_over_the_ssh_edge (clone, empty, paths default, pull "no changes found"), strict
  host key. Commit 1900f5aca on branch agents/w-interop-hg-ssh-clone (over main a0175d10b).
- Studio: persistent clone ~/.cache/w-interop/src, worktree ~/.cache/w-interop/wt (re-added per piece), target
  ~/.cache/w-interop-target. Run r3 (fmt + `--test cli stock_hg_`) running.
- LANDED 630eb8d76 (merge dd614c59f) 2026-11-20 ~04:55Z: r3 stock_hg_ 2 passed 2 ignored, fmt clean. Reported.

## Piece 3: watch and un-ignore -- started ~04:55Z
- A-680 2b HTTP hg round trip already un-ignored on main by g303 (7c71c8048). A-692, A-695 on main.
- r4: svn:// leg run --ignored on main (Studio worktree ~/.cache/w-interop/wt) to see where it stops.
- Worktree now ~/slates-work/w-interop-hg-land (branch agents/w-interop-hg-ssh-land).
- svn:// leg on main dd614c59f (r4): checkout refused `E170001: No access allowed to this repository` (lookup now
  works). Reported to main (w-svn unreachable by SendMessage). Stays ignored.

## Piece 4: widen -- started ~05:10Z
- ci/interop/git-matrix.sh (branch agents/w-interop-matrix, bae36a13b): anchor with HTTP+SSH edges, push a real repo,
  ~26 rows (clone, log, blame, diff, branch, tag, merge, rebase, fetch/prune, shallow, partial, ssh). Prints PASS/FAIL.
- r5: git/git mirror (~/.cache/w-interop/git-git.git) through the debug slates binary, STEP_LIMIT 1800. Running.
- NEXT: record results (GAPS line), report failures to main/w-git; then hg (hg's own repo) and svn matrices.
- r10 (main 9f51d75, own Studio target): full git/git push over HTTP: shard 0 spins 3559 ms, daemon killed, git hangs
  (rewind rpc post data); over SSH closed after 225 s. r11 with PUSH_REFS=v1.0.0 cut (3.4 MB): push PASS both edges;
  clone/partial/ssh clone FAIL "upload-pack: the request needs more room than the server admits"; shallow PASS;
  deepen FAIL "possible repository corruption". 4/27. All reported to main (w-git unreachable).
- Landing: script (same-heads fixed, PUSH_REFS documented) from w-interop-scratch/git-matrix.sh into worktree
  ~/slates-work/w-interop-matrix-land (branch agents/w-interop-matrix-land), one GAPS line, push.
- Rules now: local runs only for landing, own target ~/.cache/w-interop-local-target JOBS=6; svn not on this Mac
  (not installing without Ada); svn legs on the Studio.
- LANDED 4a: 003936b3e (git-matrix.sh + GAPS line). Reported.
- 4b: ci/interop/hg-matrix.sh (25 rows) on branch agents/w-interop-matrix-hg (b6e76c1d0, in worktree
  ~/slates-work/w-interop-matrix-land, over main 003936b3e). r14 on the Studio: hg's own repo (~/.cache/w-interop/hg-src)
  cut at 1.0, then whole, binary at main 9f51d75. NEXT: land script + GAPS line, report failures; then svn matrix.
- LANDED 4b: 478585893 (hg-matrix.sh + exec-failure fix in both scripts + GAPS line). Went in as 3 branch commits
  (b6e76c1d0 "(scratch)", ca4e8a157, the landing) plus merge -- not squashed; told main.
- hg findings (main 9f51d75): HTTP push 413 from 189 changesets; no `lookup` (identify URL, clone -r); SSH push waits A-696.
- NEXT (piece 4c): svn matrix (ci/interop/svn-matrix.sh) run on the Studio (no svn on this Mac; not installing without
  Ada): svn:// is refused E170001 (reported), so HTTP/DAV legs + svnserve control; then re-run git/hg matrices as
  w-git/w-hg fixes land (A-704 follow-ups, 413s, lookup, A-696). Worktree ~/slates-work/w-interop-matrix-land.
- Studio state: clone ~/.cache/w-interop/src, wt ~/.cache/w-interop/wt (main 9f51d75), target ~/.cache/w-interop-target,
  sources git-git.git, git-src, hg-src; matrices' scratch matrix-git, matrix-hg*. Delete at END of goal.
- 2026-11-20 ~06:00Z: never END for context (common.md). Main has 7bedc3a88 (ra_svn commits, svn:// + svn+ssh) and
  5c6eb940d (`slates repository import NAME PATH`). Running svn_interop ignored legs --ignored on the Studio (piece 3).
- LANDED piece 3 part: 41c2e662e svn:// round trip un-ignored (passed --ignored at main 4785858, r17). svn+ssh
  E210002 closed; HTTP legs '/project' path not found (A-681 DAV reads) -> stay ignored; reported.
- 4c: ci/interop/svn-matrix.sh written (uncommitted in w-interop-matrix-land), seeds by `repository import` of a
  git_to_svn_dump.py dump of git/git (LIMIT 2000). NEXT: push branch, run on the Studio, land with a GAPS line.
- LANDED 4c: merge 4ac4c6526 (svn-matrix.sh + GAPS). svn:// 22/27; lock E170003 refused; svn+ssh "svnserve -t is not
  served yet"; HTTP path not found (A-681). Reported.
- QUEUE NOW: watch main; on each fix (w-git: large push spin / upload-pack room / deepen; w-hg: 413, lookup, A-696;
  w-svn: lock, svnserve -t on SSH edge, A-681 DAV reads) re-run the matrix / un-ignore the stock test, land, report.
  Remaining ignored: cli.rs stock_hg ssh round trip (A-696); svn_interop http round trip + locks (A-681), svn+ssh.
- 2026-11-20: checked with merge-base --is-ancestor: a0175d10b 630eb8d76 003936b3e b17700bb0 41c2e662e 2d8f041c6
  4ac4c6526 all on origin/main. Scratch branches agents/w-interop-git-ssh, -hg-ssh-clone, -matrix hold only superseded
  drafts of what landed (checked file by file); nothing finished off main. Monitor on main running (re-arm on expiry).
- 43551dc93 (A-711 hg push admission) and 3691deb5c (A-696, hg SSH push; w-hg un-ignored the SSH round trip) on main.
  r22: hg matrix re-run (cut 1.0 and whole) on a fresh build of main. NEXT: land a GAPS line with the new count.
- hg re-run (r20, main bc2803d): 17/24; push of hg history (cut 1.0 or whole) now spins shard 0 and the daemon is
  killed (`bad HTTP status line`); reported for w-hg.
- LANDED 168ddfa96 (on main, checked): svn+ssh round trip un-ignored (passed --ignored at main a146359, r21); svn
  matrix 24/27 (lock E170003, HTTP A-681 remain). Reported.
- r22: git matrix re-run for A-713 (a2f0fb970) with cuts v1.0.0 and v2.0.0. NEXT: GAPS line + report.
- Rule (main): an A-number is mine only after my push of its amendments.tsv line on agents/fanout-state succeeds
  (pull, append next free, bump "# next free", commit, push; on reject repeat). My pieces so far need none.
- r22 v1.0.0 cut on main 168ddfa: git matrix 26/27 (A-713 fixed clones); checkout-tag fails only because the cut push
  has no tags (script) -> change row to check out an old commit.
- r22 v2.0.0 cut (56 MB): push spins shard 0, daemon killed (both edges). Reported.
- LANDED 78eea35b9 (merge a304ec440; on main, checked): git matrix checkout-old row + GAPS line (git 26/27 at v1.0.0
  since A-713; v2.0.0 push spins; hg 17/24 since A-711/A-696). Monitor b69za9xas on main (re-arm on expiry).
- Gotcha: never pgrep for 'git fetch' in a wait loop: the monitor's fetch loop matches forever.

## Piece 5 (main ~07:30Z): A-681's remainder -- stock svn over http(s). Handed from w-svn.
Done when: svn_interop.rs HTTP round trip un-ignored + passes with stock svn 1.15, svn matrix HTTP rows pass.
State on main: svn DAV site (crates/svn/src/dav/site.rs: OPTIONS, PROPFIND, GET/HEAD, REPORT log-report; others 501),
server site crates/server/src/vcs_http/svn.rs (SvnSite, SvnStores) and lender vcs_store/svn_view.rs ServedRecords --
but SvnSite is NOT composed into the daemon: ToolSites<G,H> (vcs_http.rs ~349) routes hg wire else git -> '/project'
404 for svn. Sources: ~/slates-work/g297-sources/{dav-1.15.0,svn-1.15.0,httpd-2.4.66}; g297 progress lines 235+.
Plan: A) compose: ToolSites gets svn, routed by shape (method not GET/HEAD/POST, or a `!svn` segment) and daemon_edge
builds SvnSite over ServedRecords; B) update-report (checkout/update: request::UpdateReport -> report::drive -> dav::Drive,
`me`/vcc resources, OPTIONS capabilities); C) commits (HTTPv2: POST me create-txn, PROPPATCH txn, PUT txr svndiff,
MKCOL/DELETE/COPY, MERGE -> repository::svn_commit::commit_work). Each part its own landing. A-numbers: claim via
agents/fanout-state amendments.tsv only if a design change needs one (A-681 parts are A-681's).
Also: re-run git matrix for A-719 part 1 (81c36bd99) and hg matrix when w-hg's push fix lands.
- Part A written: svn::dav_request + test a_request_is_subversions_by_its_method_or_its_special_segment;
  ToolSites<G,H,S> with Svn arm; daemon_edge DaemonSvnSite over ServedRecords. Scratch b8903064f pushed as
  agents/w-interop-a681. MISTAKE: ran `git checkout -b x` in w-interop-matrix-land (rule breach; no file change) -- the
  worktree is now on local branch `x` (same commits); left as is, told main. Mac disk 33 GB -> tests on the Studio.
- LANDED part A: 04da3ae92 (merge 7b46fbdcd; on main, checked). Unit 7/7 (Studio r24-ish), stock svn over HTTP:
  info/ls/cat/log pass. Worktree ~/slates-work/w-interop-a681-land (branch agents/w-interop-a681-land) for B and C.
- Part B next: REPORT on `!svn/me` (ra_serf report target under HTTPv2, util.c svn_ra_serf__report_resource) is
  Resource::Unserved -> "requested report is unknown". Need: resolve `me` for REPORT; Asked::Update(UpdateReport) ->
  report::drive::Drive (new(report, uuid)) -> dav::drive::Drive writing; streamed as Report variant like log.
- Part B written (scratch 3e4dfd7de, pushed agents/w-interop-a681b; worktree w-interop-a681-land): report.rs
  WholeCommand/WholeItem/WholeRefusal/whole_report (reuses Reporter checks); dav/update.rs UpdateWalk (src/dst URL ->
  repos path, depth, items, streamed resume via dav::Drive::take_written + Body::drain); site.rs Resource::Me (!svn/me),
  Walk {Log, Update}, Answer/Report now Debug-only derives, OPTIONS SVN-Allow-Bulk-Updates Prefer; test
  an_update_report_on_me_streams_a_checkout_and_refuses_a_revision_past_the_youngest. r25 on Studio running.
- LANDED part B: 7f81be683 (fast-forward; on main, checked). r26: svn dav::/report:: 116/116, fmt clean; matrix
  ROUTE=http: checkout/export/update pass (12/27); blame/diff unknown reports; commits POST 501.
- Worktrees now: ~/slates-work/w-interop-a681-land (scratch, branch agents/w-interop-a681-land) and
  ~/slates-work/w-interop-land (LANDING: branch agents/w-interop-land == main tip; next landing: `git merge --ff-only
  origin/main` then `git merge --squash <scratch branch>`; scratch branches carry "(scratch)" commits).
- Part C next: HTTPv2 commits. ra_serf commit.c flow: POST !svn/me create-txn (skel body) -> 201 + SVN-Txn-Name,
  PROPPATCH !svn/txn/NAME (log), PUT !svn/txr/NAME/path (svndiff), MKCOL, DELETE, COPY (Destination), MERGE on the
  public URL (body names txn) -> commit via repository::svn_commit::commit_work; DELETE txn on abort.
- Part C (svn side green r29: dav::commit 3 new tests, 135/135): dav/commit.rs DavCommit (POST skel, PUT/MKCOL/DELETE/
  COPY/PROPPATCH/MERGE -> EditCommands via Drive::edit typed API added in commit/drive.rs). Server side written:
  VcsStores.dav_commits table (one per repo+principal), SvnStores begin_commit/on_commit/land (defaults None;
  ServedRecords implements), SvnExchange::commit_side, Status CREATED/NO_CONTENT/CONFLICT/PRECONDITION_FAILED/LOCKED.
  Scratch on agents/w-interop-a681c. NEXT: Studio run server vcs_http::svn + svn_interop http --ignored.
- LANDED part C: d858d1904 (merge b0655e8a3; on main, checked) -- HTTPv2 commits + edge 204. Landing-tree run (r33):
  svn dav::/commit:: 135/135, http-edge connection 20/20, server vcs_http::/vcs_store::/svn_commit 127/127, svn_interop
  4 passed 1 ignored (HTTP round trip PASSES, un-ignored), fmt clean. Matrix: HTTP 23/27, svn:// 26/27.
- PIECE 5 DONE per main's criteria. Owed (GAPS): LOCK/UNLOCK + commit lock tokens (lock test still ignored); reports
  file-revs (blame), diff's, mergeinfo (merge); PUT body whole in room; abandoned txn expiry.
- Next: tell main; ask nothing; continue queue: re-run hg/git matrices when w-hg/w-git push-spin fixes land; monitor.

## Piece 6 (main ~08:30Z): (1) HTTP LOCK/UNLOCK + commit lock tokens; (2) PUT streamed; (3) abandoned txn deadline
- (1) written: commit Drive::present_lock/keep_locks; DavCommit::present/keep_locks/if_tokens (+test); server
  CommitHeaders(If, X-SVN-Options, Timeout, Lock-Token, version_text), LOCK/UNLOCK via SvnStores::lock_verb
  (ServedRecords lands Record::Locks), MERGE presents lock-token-list + keep-locks; lock test un-ignored.
  Scratch agents/w-interop-locks. Files told to main (w-reaper takes blame/diff/mergeinfo reports).
- LANDED (1): d8eabb9e8 (merge f5cbdd1b7; on main, checked). Landing-tree run: svn 136/136, server 116/116,
  svn_interop 5/5 none ignored (HTTP lock session passes). Reported.
- (2) next: PUT body streamed into the drive (bounded window), §4.17.1 "A push's intake". Plan: SvnExchange::body()
  feeds each run to the transaction's open file as a TextdeltaChunk (open file at first run, close at body_end), so the
  exchange holds no body; DavCommit gets begin_put/put_chunk/end_put; on_commit per run.
- LANDED (2): 15f4dbdde (fast-forward; on main, checked). Run over b3b267347: svn 137/137, server 116/116, svn_interop
  5/5, matrix HTTP 24/27. Studio disk fine (1.1 TiB; kiln's "GB free" is memory); matrix scratch removed.
- (3) next: abandoned transaction released at a derived deadline. Plan: VcsStores.dav_commits value gains `last_ns`
  (owner clock wall ns at last step); deadline derived = the edge's idle wait bound? Find the edge's per-connection idle
  bound (Bounds) or the liveness/observation budget; sweep on begin/take (bounded scan of the repo's entries) + on a
  timer? Prefer: expire lazily on every table access (begin, take) across the whole table -- bounded by its bound.
- LANDED (3): 3be8fd765 (merge 67920ccf8; on main, checked). Pre-push run on landing tree green; the final merge's
  15 server files were pushed before checking (slip, told main); post-hoc run on main 67920ccf8 green (svn 137, server
  117, svn_interop 5/5). Piece 6 DONE.
- Next: git + hg matrices on main 67920ccf8 (A-719 p1, 765a19ccc, A-720 p2b landed).

## Piece 7 (main ~10:00Z): interop on other platforms -- Windows (jupiter f766f09294f2e17e3b8a631ffd4e6a4b) first, then Linux
- git matrix on main 67920ccf8: v2.0.0 cut push still spins shard 0 (3554 ms), daemon killed; hg whole re-running (r49).
- jupiter: git 2.56.0.windows.2, OpenSSH, cargo 1.99, uvx (hg 7.2 via uvx), NO svn (not installing without Ada).
  Clone C:\Users\corph\.cache\w-interop\src, target C:\Users\corph\.cache\w-interop-target. r50: git_interop +
  svn_interop on Windows (background).
- r51 release hg push (main 1533d52b): killed at 183 s (shard 0 spins 1093 ms > 1051 ms window), daemon peak RSS
  13,861 MiB, matrix 17/24. Reported to main for w-hg. Release target ~/.cache/w-interop-release-target (Studio).
- r50 Windows git_interop+svn_interop building on jupiter.
- LANDED 4997b707f: svn matrix svnrdump + svnsync rows (byte-identical with fixtures on the reads repo, 29/29; git-2000
  svnrdump spins -> w-svn). Reported.
- r55: release hg whole push on main (A-732 p2, 5a917afcd+) with RSS sampling. r50: Windows interop on jupiter still
  building (first Windows build is long).
- r55 release hg push on 4997b707f (A-732 p2 in): killed at 194 s (spin 1080 ms), RSS 13,450 MiB, nothing durable;
  restarted daemon spun again after recovery; matrix 17/24. Reported.
- Windows: git_interop/svn_interop/cli.rs are #![cfg(unix)] -> 0 tests on jupiter. Proving by use: r57 builds
  slates.exe + git matrix (v1.0.0 cut) under MSYS bash. Porting the interop tests to Windows = later piece.
- Revprop row (A-702 p2) BLOCKED: no CLI verb sends SetRepositoryPolicy; proposed `slates repository hooks NAME --hook
  POINT=PROGRAM` to main; will start it after r57 unless told otherwise.
- svnrdump spin: w-svn fixing (listener never yields while client drains); re-run row when it lands.
- svnrdump row green (r58, main 0f756ec7 w/ a469a6b85): 72 MB in 14 s, matrix 29/29. Reported.
- Policy verb (piece 8, owner main): scratch agents/w-interop-policy (ac5b63c03): ipc DescribeRepositoryPolicy +
  ReplyBody::RepositoryPolicy (appended; wire_order publish pending r59), server repository::describe_policy +
  wire_* converters + test a_repositorys_policy_is_read_and_set_by_its_owner_alone, client describe/set +
  RepositoryPolicy type, cli `repository policy NAME [--hook POINT=PROGRAM]...` + grammar test, svn_interop test
  a_repository_policys_hook_lets_stock_svn_change_a_revision_property. NEXT: apply wire_order.txt diff from r59, land,
  then revprop matrix row (svn:// + svn+ssh), then branch verbs.
- LANDED policy verb 870a7d270 (merge b3b877856; on main, checked). Reported. change-rev-prop2 no-hook bug -> w-svn
  (test landed ignored).
- Revprop matrix rows (svn:// + svn+ssh, hook set via policy verb) scratch 606c59c4f on agents/w-interop-revprop; r62.
- Then: branch verbs `slates repository branch create|bind|retire` (CreateBranch/BindBranch/RetireBranch).
- jupiter r57 (Windows slates.exe + git matrix) still running.
- LANDED revprop rows 1a0d9ae01 (on main, checked): 32/32 both datasets. Reported.
- NOW: branch verbs `slates repository branch create|bind|retire` -> CreateBranch/BindBranch/RetireBranch.
- LANDED branch verbs 1794a768a (on main, checked). By-use: CLI branch not in git refs -> w-git (test ignored).
  (Sent wrong id 40dfe94a4 first, corrected. RULE FOR ME: copy ids from push/log output only.)
- Repository verbs owed by A-685 all on CLI now (create, import, policy, branch create/bind/retire).
- NEXT: Windows (jupiter r57) results; then Linux when adacachy has room.
- r67 release hg whole push on main 7b93d68c3: PUSH PASSES 142 s (~400 rev/s), RSS 5,460 MiB; clones refused
  PastAdmission (asked 228144 / stream 7081) -> w-hg; matrix 4/24. Reported.
- Windows by use (jupiter, slates.exe from 9e9cfbd, MSYS git-matrix, git/git v1.0.0 cut fetched by tag; full mirror
  clone fails schannel): push HTTP+SSH, ls-remote pass; clone spins shard 0 (2.3 s) -> daemon killed x3; edges come back
  on NEW ports after restart (Windows-only; macOS keeps). 4/27. Reported. r73: rebuild at current main + rerun.
- r73 (jupiter): rebuild at main 95044a3; slates_server rustc alone runs 25+ min single-core (debug) -- slow, not
  stuck; no foreign lock holder (mine oldest cargo, 03:50:39). Main's rulings: Windows edge port parity -> w-reaper
  (WSADuplicateSocketW); clone spin -> rerun on current main, send A-740 line if it still spins.
- r73 Windows on main 95044a3 (build 75 min): 4/27; clone spins in vcs_http.rs:834 drive task (poll 11, 2437 ms);
  restarted daemon spins in daemon.rs:1094 start_shard (poll 12, 2328 ms); ports change per restart. Reported.
- Windows binary now current at C:\Users\corph\.cache\w-interop-target\debug\slates.exe (main 95044a3).
- NEXT: hg matrix on Windows (uvx hg) with the same binary; Linux when adacachy has room.
- Windows hg (r80, main 95044a3): 4/24; push 80 s; clones PastAdmission. hg on Windows via wrapper
  C:\Users\corph\.cache\w-interop\bin\hg (uv run --with mercurial==7.2 python -c dispatch.run) since uvx hg.exe can't
  load python312.dll.
- LANDED cefd516dd (on main, checked): GAPS per-platform interop counts. Reported.
- NEXT: Linux (adacachy) when it has room; re-run matrices as w-git/w-hg/w-reaper land fixes.
- Linux (adacachy: git 2.56, ssh, uv, no svn, load 56): BLOCKED by a gap -- no Linux path to mint VCS credentials
  (issuer surface = anchor-child descriptor; anchor runs no child). Reported to main with routes. Not building there.
- Waiting on: w-git (v2.0.0 push spin, clone spin on Windows, CLI branches as refs), w-hg (clone admission), w-reaper
  (Windows held edge listener), w-svn (change-rev-prop2 no-hook), Linux credential route. Re-run matrices as they land.

## Piece 9 (main ~05:40Z): svn_interop on >=90d405247; hg bookmarks by-use test; hg release clone rows >=2aeeac954
- hg_interop.rs is on main (w-reaper's move landed): test stock_hg_sees_the_bookmarks_the_cli_makes_retires_and_binds
  written there (scratch 5652882a9, agents/w-interop-hgbook). r?? Studio: svn_interop + hg_interop + git_interop.
- Then: release hg matrix clone rows (clone, clone-b, clone-rev, ssh-clone; stream expected red) + hg verify + RSS.
- svn_interop 7/0 ignored, git_interop 6/0 ignored, hg_interop new bookmarks test passes with --from branch:default:0
  (`--from default` NotFound: plain names are bookmarks; asked w-hg). LANDED 295d8723d (on main, checked).
- r86: release hg full matrix on main >=2aeeac954 with RSS sampling (clone rows + verify).
- r86 release hg on main 295d8723d: push 142 s; HTTP clone 41 s + verify 12 s, clone-b 36, clone-rev 39, stream 50 PASS;
  20 rows passed; ssh-clone STALLS (0% CPU both sides, 25 MB) -> w-hg; daemon RSS >=12.4 GB during clones. Reported.
- hg matrix bookmark-push row fixed (hg exits 1 on no changes even when exporting): scratch 3e1983bc9
  (agents/w-interop-hgrow). r89: hg cut 0.9 + git v1.0.0/v2.0.0 on main with A-745 git 3a/3b. NEXT: land row fix,
  report git, rerun Windows git matrix with a fresh jupiter build (75 min).
- r89 (3e1983bc9, debug): git v1.0.0 27/27 GREEN. git v2.0.0: encode spin git_encode.rs:345 (poll 162167) then 78x
  restart loop: each daemon "stop watch could not be installed (budget 10000 ms ... 35963 ms); stopping", exit 0.
  Reported. hg 0.9 23/24 (bookmark-push row: DIAG commit 513211478 prints debugpushkey; rerun pending).
- Main's routing: ssh-clone deadlock + clone RSS -> w-hg; `--from default` lookup -> w-hg (then switch test);
  Linux issuer -> w-reaper; Windows ports A-748 -> w-reaper; Windows clone spin -> w-k90-vendor; restart spin -> w-git.
- Next runs as fixes land: hg ssh-clone row (RSS sampled to the end, no stops); Windows git+hg on current main;
  Linux matrices after w-reaper's issuer.
- r95 (release, SSH_VERBOSE) hg 21/24, peak RSS 11,257 MiB, wall 1768 s: ssh-clone stalls after "exec request accepted"
  (24M written, 1200 s limit); ssh-push downstream; bookmark-push FAIL. Reported.
- bookmark-push root cause: the server never advertises the `pushkey` wire capability, so stock hg's listkeys returns {}
  without asking (debugpushkey --debug sends capabilities only). Reported to main for w-hg (offered to land it).
- LANDED 699c4aed9 (merge 7e1b7da88): hg_interop stock_hg_pushes_a_bookmark_and_a_clone_sees_it (6/6 pass), the matrix
  bookmark-push row checks the server via debugpushkey (FAIL until pushkey is advertised), SSH_VERBOSE.
- A-758 claimed (fanout-state 732d315c9) and LANDED dbd497bbc: hg `pushkey` advertised + served over SSH and HTTP through
  the one push driver (serve::keys: one advisory pushkey part, heads force), unknown namespace typed refusal answered 0
  with words; red-first by-use tests stock_hg_lists_and_moves_keys_over_the_{vcs_http,ssh}_edge (incoming -B,
  outgoing -B, debugpushkey list/move/stale/delete/foreign). hg lib 123, server hg 36, hg_interop 8/8 green on merged
  commit. Fixed my wrong A-654 citation on 699c4aed9's test (-> A-657). Force-pushed my own scratch branch once (rule
  breach, reported). OWED: pushkey inside `batch`.
- r103 running (release, main 36c6ed55d): hg matrix with -vv (ssh-clone after rekey fix 422a75ec9), then git v2.0.0.
- r103 (release, base 36c6ed55d): hg 23/24, ssh-clone PASS 54 s after rekey fix (9 rekeys), RSS 8,246 MiB, wall 438 s;
  bookmark-push FAIL (pushkey after base). git v2.0.0 22/27, RSS 8,735 MiB, wall 680 s: restart loop gone; encode spin
  git_encode.rs:345 remains; deepen needs-more-room; partial-clone promisor fetch; git ssh-clone MAC incorrect (new). Sent.
- Local worktrees w-interop-land and w-interop-a681-land removed (landed). r110 running: hg + git v2.0.0 release on
  current main (has 0012cc171, dbd497bbc). Rule: merge origin/main before each piece/test, name base commit.
- r110 (release, base 944588f6a): hg 24/24 (first all-green; RSS 10,681 MiB, wall 444 s). git v2.0.0 7/27: encode spin
  killed -> restart -> start_shard recovery spin daemon.rs:1179 loop; clones cut (curl 18). Routed by main.
- LANDED 04c3fa62d (merge 441bf8392): batched pushkey (session::Batch; SSH resumes after push; HTTP by POST only, GET
  405 as 7.2). Red 49933eeea, green on merge 5e7b3c9f5: hg lib 124, server hg 37, hg_interop 10/10.
- Main is now session slates-72 (slates-7a gone). r119 running: git v2.0.0 release on current main (6737b04a7), then hg
  after 306214c57.
- Main is now session slates-9a (kiln restarted sessions). r119 git v2.0.0 (base 85d66d9cb, has 6737b04a7 + 67dd4ef40):
  24/27, 0 spins/kills/restarts; FAIL deepen (needs more room), partial-clone (promisor), partial-blame. RSS lost with the
  kiln restart. Reported. r2 running on Studio: hg full + git v2.0.0 release, RSS sampled, log to ~/.cache/w-interop/r-*.txt.
- r2 (release, base 26c98c76d): hg 24/24 RSS 12,141 MiB wall 1,093 s (clone-b 357 s regression -> w-hg); git v2.0.0 24/27
  RSS 7,421 MiB, 0 spins/kills/restarts; deepen + partial-clone -> w-bugs (inbox 5efbb7566). Ratios ~145x (hg 84 MiB
  store; git 51.3 MiB). Main now slates-9a.
- LANDED per-row RSS in git/hg/svn matrices (rss= per row, run peak after summary). Next: hg rerun after w-hg's fix.
- (2026-11-20 afternoon) svn r10 (base 9d4c5e5db): 30/32 x4 (reads + git-2000, svn + http routes); revprop rows wait for
  A-645 (a) root mount (w-reaper). svnsync 1,068 s svn:// / 524 s http; peak 2,511 MiB vs 437 MiB dump -> w-svn.
- Windows (jupiter, debug, 9d4c5e5): hg 1.0 cut 24/24 (wrapper now python -P); git v1.0.0 27/27 after LANDED 210302b1b
  (git-matrix default branch = cut's branch). One exit-143 restart each run -> g226; lost port -> w-reaper.
- Linux (adacachy, release, f95edf68e): git v1.0.0 27/27; issuer claim EINTR intermittent (issuer_route::claim recvmsg,
  code 4) -> w-reaper. r26 running: hg-src stepwise clone, then git v2.0.0 + hg full.
- hg quiet/loaded pair (r31, Studio, 9d4c5e5db): quiet clone-b 40 s / loaded (32 burners, load ~55) 84 s; small rows 5-6x;
  loaded RSS drops to <300 MiB between clones. Sent to w-hg. Main session slates-9a vanished; waiting for the new main.
- LANDED 2e7756638 (main b86f0a4a2): ipc issuer_route claim/answer retry EINTR within patience (uninterrupted()); Linux
  test slates-ipc issuer_route 3/3 on adacachy. Linux r34 (f95edf68e) was refused EINTR twice at load ~80. r36: Linux
  release build of 2e7756638, then hg full + git v2.0.0 runs.
- (2026-11-20 night, restarted by main) Queue fixed by close-list C: (C) HTTP v2 rows, Linux counts; (R) r110 rerun;
  (P) 93 perf vs stock servers. Branch agents/w-interop-wake 907c246ac (over main 71db6d157):
  - 2b25dc78c anchor's await_observation polls the issuer route's listener (IssuerRoute::readiness): with the EINTR fix
    in, Linux claims then timed out ETIMEDOUT (code 110) at load ~65, as the anchor answered only once a turn and a
    running daemon's turn is up to the observation budget = the claim's patience. Blocks the Linux counts. Linux
    slates-ipc issuer_route 4/4 (new a_waiting_claim_makes_its_route_readable); macOS release build clean.
  - 907c246ac svn-matrix.sh: anchor --vcs-store $WORK/store, trap unmounts project.svn (A-645 (a), w-reaper).
  - Running: r2 (Studio) release build + svn matrix reads.dump both routes; r3 (adacachy) Linux release build + ipc test.
- r4 (Studio, release 907c246ac): svn matrix reads.dump 30/32 both routes; revprop rows now
  "could not show this repository's hook its repository: Volume(NoSpace)": svn_presenter slot_for makes the view volume
  Dynamic { max: 0 } (a 0-byte ceiling). w-reaper's code -> inbox/w-reaper-from-w-interop.md. HTTP v2 rows wait on it.
- r5 (Studio): r110's rerun on 907c246ac: git v2.0.0 then hg full, release. r3 (adacachy): Linux build of the wake fix.
- CLOSED R r110 rerun (r5, Studio release 907c246ac): git v2.0.0 26/27 spins 0 (deepen "bad pack header" -> w-bugs),
  hg 24/24 spins 0. Close note in inbox/main-from-w-interop-close.md.
- r3 on adacachy lost to a runner restart after ipc 4/4; r1 (adacachy): cargo test -p slates-api --lib role::anchor,
  compiles the Linux anchor arm; land agents/w-interop-wake on green.
- P started (C items wait on w-reaper's view-size fix and the wake landing): r3 (Studio) git_scale.sh stock+slates,
  3 runs, release 907c246ac, git/git bare. Then hg_scale.sh, svn_scale.sh; git-http-backend and mod_dav_svn still owed.
- LANDED 2b25dc78c (issuer wake: await_observation polls IssuerRoute::readiness) + 907c246ac (svn-matrix --vcs-store
  and view unmount) via main 90e9b720c. Tests: Linux slates-ipc issuer_route 4/4, slates-api role::anchor 15/15 (1
  ignored), macOS release build clean. r4 (adacachy): Linux release build of main for the Linux counts.
- r4: Linux release build of main 90e9b720c, 270 s. adacachy has no svn/svnadmin/svnrdump/svnsync: Linux svn counts need
  an install (Ada's go; asked through main). r5 (adacachy): hg full + git v2.0.0 on it.
- CLOSED C Linux counts (r5, adacachy, release main 90e9b720c): git v2.0.0 26/27 (deepen, w-bugs), hg 22/24 (spins 5,
  kills 4 -> GAPS 3760530f5, w-hg), git v1.0.0 27/27 earlier; svn not countable (no svn on adacachy; Ada's go).
  Left: C HTTP v2 rows (waits on w-reaper's view volume max 0); P perf vs stock (git_scale on the Studio when it has
  memory; it answered nothing at 6 GB free).
- P r7 (Studio, release 907c246ac, git_scale.sh stock+slates x3, free mem 55 MiB at start): stock git daemon best
  push 13.5 s, clone 12.7, clone-again 12.5, inc-push 0.17, inc-fetch 0.18, shallow 1.01, partial 7.29. slates: push
  and incremental push failed all 3 runs (curl 18 at 64-86 s), so its clone/fetch rows (0.04-0.06 s) read an empty
  repository: no slates numbers yet. BENCHMARKS already records this blocker (git/git whole push, w-git). Also my
  git-git.git has refs beyond branches+tags (stock objects check DIFFER 436,736): rebuild the dataset as a plain bare
  clone before recording. r2: slates leg alone with KEEP_LOGS to name the cause for w-git.
- r2 (slates leg alone, KEEP_LOGS): whole push dies 70.6 s, no spin/kill/refusal in the anchor log -> w-git
  (inbox/w-git-from-w-interop.md); git perf waits on it. Running: hg_scale + svn_scale (git-2000.dump), stock+slates x3.
- P svn (r4, Studio, release 907c246ac, git-2000.dump, load 37 -> 100: NOT a recordable floor), best of 3, svnserve vs
  slates: load/import 129.7 vs 21.5 s (6.0x); checkout 8.81 vs 10.15 (slates 1.15x slower); log 0.204 vs 0.096
  (2.1x); commit 2.50 vs 2.39; update 0.880 vs 0.845; update-1000 2.86 vs 4.03 (slates 1.4x slower). Far from an
  order of magnitude; checkout and update-1000 slower. Re-measure quieter before recording.
- hg r4: every step exit 127 (my HG passed as a string with spaces; harness runs it as one program). Rerun via a
  wrapper ~/.cache/w-interop/bin/hg (r5).
- Main's order: land w-reaper's ef3247236 (view sized to its content) myself. Merged onto main as f09d464ec
  (agents/w-interop-a645; 3 conflicts resolved keeping both sides). r6 (big Studio): presenter lib, store tests,
  svn_interop revprop x2 + view mount test. Then push, rerun svn matrix (HTTP v2 rows). r5 (hg perf) also on the Studio.
- LANDED w-reaper's ef3247236 via f09d464ec, main a51023f57 (big Studio svn 1.15: presenter 2/2, store 3/3,
  svn_interop revprop x2 + view mount 3/3). w-reaper told. r7 (big Studio): waits for r5 (hg perf), then release build
  of main + svn matrix reads.dump and git-2000.dump over svn and http routes -> HTTP v2 rows.
- P hg (r5, Studio, release 907c246ac, load 60-98; NOT a floor): hg serve vs slates best of 3: push 22.6 vs 136.4
  (6x slower, a spin+kill in hg_push::unbundle), clone 16.4 vs 24.0, inc-push 0.26 vs 0.30, inc-pull 0.23 vs 4.22
  (18x slower), stream 0.89 vs 48.1 (54x slower). -> w-hg inbox. 93 perf status: svn near parity (6x on load, 2x log,
  slower checkout/update-1000), hg slower on 4 of 5, git blocked (push cut at ~70 s, w-git). Order of magnitude not met.
- r7 (Studio, release main a51023f57): svn matrix reads.dump 32/32 svn AND http routes (revprop rows green, spins 0,
  mounts 0). git-2000.dump svn route 30/32: revprop-svn/ssh "could not show this repository's hook its repository: its
  owner shard did not answer in time" (presenting a 2,000-revision view on demand at the hook misses the deadline);
  http route result pending.
- Main 00:22: w-perf takes hg serve side (pull 18x, stream 54x); w-hg keeps push. My next: svn checkout and
  update-1000 by phase -> inbox/w-svn-from-w-interop-perf.md. r8 (Studio, load 5.7): ~/.cache/w-interop/svn-phase.sh
  (info / ls -R / export / checkout; diff --summarize / update-1000; client CPU, server CPU, sample of the daemon),
  svnserve --threads vs slates, 3 runs, git-2000.dump.
- CLOSED C HTTP v2 rows (r7): http route all HTTP rows green on reads + git-2000; reads 32/32 both routes. Red left:
  revprop-svn/ssh on git-2000 (repos_for_hook's 1 s LIVENESS_BUDGET_NS bound on the first view) -> w-reaper + main.
  My C items done (svn on Windows/Linux wait on Ada's go). R done. P: r8 svn phase split running; git waits on w-git.
- Main 00:30: the revprop rows' hook-view bound is mine (w-reaper told, inbox/w-reaper-from-w-interop-hook-view.md).
  Branch agents/w-interop-hookview: ac5f6c48f red test (svn_interop a_hooks_first_view_of_a_long_history_..., 2,000
  revisions imported, start-commit hook reads $1/db/current via DAV POST), bdf99f92d fix (repos_for_hook drives
  view_turn turns on the owner, each a step quantum, answering Laying/Refreshing/Shown; refused only when a turn is not
  answered in the owner's liveness window or moves nothing). r9 (big Studio): red at ac5f, green + hook/view tests at
  bdf9, presenter lib. r8 (phase split) died: AUTH=() unbound under set -u on bash 3.2 -> fix and rerun after r9.
- r9: NOT red: the one-file 2,000-revision test passed on the test-only commit (22.8 s); fix commit 4/4 + presenter 2/2.
  e14493d62 widens the test's tree to git/git's 4,872 files (each revision's file carries trunk's listing). r10: red with
  main's presenter swapped in, then green at the fix + hook/view tests.
- LANDED hook-view fix: bdf99f92d + tests ac5f6c48f/e14493d62, main e14493d62. Red (main's presenter + 4,872-file
  2,000-revision test): hook unrun, POST 404; green 4/4 (+ revprop x2, view mount) and presenter 2/2, big Studio debug.
  w-reaper told. r11 (big Studio): release build of main, svn matrix git-2000 both routes (revprop rows), then the fixed
  svn phase split (AUTH expansion fixed) for w-svn.
- CLOSED revprop rows on git-2000 (r11, release main e14493d62): svn matrix 32/32 both routes, spins 0. Close note added.
- Phase split stock side (r11, load ~4, svnserve --threads, best of 3): info 0.046 s; ls -R 0.056; export 0.948
  (client 0.85, server 0.54); checkout 3.540 (client 2.60, server 0.53); diff --summarize 0.141 (server 0.13);
  update-1000 1.887 (client 1.16, server 0.42). slates side failed: repository create needs --vcs-store on main ->
  script fixed; svn_scale.sh has the same break -> w-perf inbox. r13: slates side only (SKIP_STOCK=1).
- svn phase split done (r13, load ~5): checkout slates 3.422 vs svnserve 3.540 (srv CPU 0.35 vs 0.53); update-1000
  1.996 vs 1.887 (srv 0.18 vs 0.42; the gap is off-CPU wait 0.73 vs 0.31 s); diff-summarize 0.122 vs 0.141; client
  CPU is the floor. -> inbox/w-svn-from-w-interop-perf.md. Left on P: git waits on w-git's push fix; hg on w-perf/w-hg;
  then all three on the quietest Studio -> BENCHMARKS.
- git receive keepalive fixes on main (0af1f2486, ec0a98155). r14 (big Studio): release build of main, clean bare
  dataset git-clean.git (branches+tags only), git_scale.sh stock+slates x3 with logs kept.
  CORRECTION: r14 NOT STARTED: kiln "not connected to the kiln server" (~01:30). Run it when kiln is back.
- Main 01:12: run w-git's R3 Windows restart-spin check (git v2.0.0 matrix on jupiter, current main >= 970950081;
  red = restarted daemon spinning in start_shard or "stop watch could not be installed" loop; green = 0 spins, kills,
  restarts); bounded; rerun once if lost; result -> w-git. (inbox note file absent; main's message is the brief.)
  r15 (jupiter): debug build of main (+ v2.0.0 tag in git-src); then the matrix run.
- r18 (big Studio): the git comparison rerun (release main with ec0a98155, git-clean.git, git_scale stock+slates x3, KEEP_LOGS). Started after kiln came back.
- r18: stock git daemon clean at load ~3-7 (push 10.77, clone 10.51, partial 6.17 best); slates failed "repository not found" (git_scale.sh lacks --vcs-store) -> w-perf. r19: slates side only with a scratch-patched copy (--vcs-store).
- r17 (jupiter): both fetches failed (slates main: curl 56 schannel; git-src has no remote), build skipped. r21: retry with http.sslBackend=openssl x3, v2.0.0 by URL from github git/git, stop unless at/after 970950081, then debug build.
- r19: slates git push still cut at 56.6-63.1 s (curl 18) on main 3ce898533 with the keepalive fixes; no server line; RSS 1.9 GiB after. -> w-git. git perf still waits.
- 07:05 main (via session slates-5b): push cutoff looks fixed (65005a07d, 7f411f580). r21 lost in its build; r2 (jupiter) is the one rerun. r3 (big Studio): git comparison on current main, both servers, x3.
- r2 (jupiter): debug build of main 5b929b8d2 (has 970950081), 1,239 s. r4: git v2.0.0 matrix on it (counts spins/kills/restarts, stop-watch lines, start_shard spins) -> w-git.
- r4 (jupiter): git-matrix.sh stopped at repository create (needs --vcs-store now for git). Fix 24086b09c on agents/w-interop-store (git + hg matrices get $WORK/store). r5 (jupiter): v2.0.0 matrix with that script on the 5b929b8d2 debug binary = the w-git R3 check and the test of 24086b09c.
- r5 (jupiter): Windows daemon refuses --vcs-store ("not supported on this platform yet"), anchor crash-loops 40x; without it repository create is refused -> Windows cannot serve git on main. R3 check BLOCKED -> w-git + main.
- r6 (big Studio, waits for r3): git v1.0.0 cut + hg full with the --vcs-store matrix scripts (24086b09c) on the release binary -> land 24086b09c on green.
- 09:43 main: Windows store lane -> w-work-mount (will tell me; then rerun Windows git/hg/svn). Land 24086b09c on green. Big Studio (adas-mac-studio.local-2) OFFLINE ~09:45: r3 (git comparison) and r6 stuck there. r8 (adacachy): release main + git v1.0.0 + hg full with the --vcs-store matrix scripts = the test for 24086b09c.
- r3 alive (not stalled): stock push 13.6 / clone 12.2; slates push 1,713 s, 4 tags "failed to update ref", clone 8+ min. Interim sent to w-git. r6 queued behind it; r8 (adacachy) testing 24086b09c.
- LANDED 24086b09c (matrices --vcs-store), main 21405836e, on main's fast-rule order. Proof runs: r8 adacachy (running), r6 big Studio (when back).
- r3/r6 lost (big Studio runner restart). Not rerun: r6 = r8 on adacachy; r3 waits for w-git tag-refusal fix (push 1,713 s, 4 tags refused). Told main.
- main: full hg_interop on current main (b9fed44e9, w-hg C1 1b) -> inbox/w-hg-from-w-interop-1b.md. r12: unpinned needs macos,disk=30g, SLATES_TEST_HG=uvx hg 7.2, log ~/.cache/w-interop-hg/hg_interop-*.log on the machine, timeout 5400.
- r12 (Studio-2): hg_interop on main b9fed44e9 16/16, 0 skips -> inbox/w-hg-from-w-interop-1b.md. Target 2.8 GB at ~/.cache/w-interop-hg/target on Studio-2.
- r8: git 27/27 with --vcs-store; hg 19 rows then known loaded-Linux spin (vcs_http.rs:850, 2 kills), scope SIGKILLed outside at 69 min. 24086b09c proven. Sent to main + w-hg.
- main: vcs_http.rs:850 spin is w-bugs' item -> inbox/w-bugs-from-w-interop-http-spin.md (scope kill: not cap, not kiln timeout, no oomd line; coincides with kiln disk headroom events). r14 queued: git A/B unpinned (macos, disk=60g) on main 43080ff29+ with P2 git half.
- r14 (Studio-2, main 1602f0aef, build 218 s): git/git dataset clone failed (curl 92 HTTP/2 CANCEL). r16: same run, dataset clone over HTTP/1.1 with 3 attempts.
- r16 (Studio-2, release a8ee99bf7, load 3-5): stock push 9.6/clone 9.4/shallow 0.90/partial 5.26; slates push 50 s refuses tags naming non-commit/non-tree (junio-gpg-pub, v1.0rc1-6), all whole clones fail "repository corruption"; inc-push even, shallow 4.2x slower. -> w-git + main.
- 10:38 Ada (via main 01a1ff2e): FOCUS GOAL 93, order C then R then P; a failure found by use goes to its owner as a
  red test. My list reordered: C (Windows matrices: w-work-mount; svn installs: Ada) blocked; R now: git tags of a
  blob/tag refused + clones corrupt -> red test dfe24c8bb (agents/w-interop-gittags, git_interop
  stock_git_pushes_and_clones_tags_of_a_blob_a_tree_and_a_tag), r18 running it unpinned; P (93 perf) waits on R.
- Red test dfe24c8bb RED locally (MacBook, kiln placed it on 4 failing machines): 3 tags refused "names neither a commit nor a tree"; -> inbox/w-git-from-w-interop-red-tags.md.

## LEDGER: "Interop with stock git, hg and svn clients proven" (2026-11-22 ~03:00 PST, for main 01a20182)
Landed today for the part: 61f26030b (svn revprop-http row; main f5475cdd8) and 53ab613bd (git matrix and git_to_svn_dump
outside injected git config; main 89f70868f; red/green on the MacBook, debug, with GIT_CONFIG_COUNT=1 tag.gpgsign=true:
main's script tag-push "unable to sign the tag" + tag-delete red, the fixed script both green; blame/diff/checkout-old/
partial-blame red in both, my 30-commit source being too short, not the leak).

### svn (ci/interop/svn-matrix.sh, 33 rows): 33/33 GREEN on both routes
- Last green: CI run 45012238025 (diag-measurer-main-svn-matrix), main 059578d78 + 61f26030b, macos-latest, Homebrew svn
  1.15.0, full.dump (14 revisions): ROUTE=svn 33/33, ROUTE=http 33/33.
- Rows: import, svnrdump-dump, svnsync, revprop-hook, revprop-svn, revprop-ssh, revprop-http, info, ls, cat, checkout,
  log, log-verbose, blame, diff, export, update-back, commit-add, commit-edit, status, propset, mkdir-url, copy-branch,
  copy-tag, switch, merge, lock-unlock, delete, revert, http-checkout, http-commit, ssh-checkout, ssh-commit.
- Large history: r11, big Studio, release e14493d62, svn 1.15.0, git-2000.dump (2,000 revisions): 32/32 svn route and
  32/32 http route (the 32 rows before revprop-http existed; svnsync 288/280 s).
- Not counted: svn on Linux and Windows (no stock svn there: an install, Ada's go).

### hg (ci/interop/hg-matrix.sh, 24 rows): GREEN on macOS; two rows red on loaded Linux
- Last green (macOS): r5 2026-11-20 ~20:59, big Studio, release 907c246ac, Mercurial 7.2 (uvx), hg's whole history
  (57,035 changesets): 24/24, spins 0. Rows: push-all, identify, clone, verify, same-tip, log, log-graph, annotate, diff,
  bookmark-push, tag-push, branch-push, clone-b, merge-push, pull-update, rebase-push, incoming, outgoing, phase-public,
  clone-rev, stream-clone, ssh-clone, ssh-pull, ssh-push.
- Suite: hg_interop 16/16, 0 skips, main b9fed44e9, Studio-2, debug, Mercurial 7.2 (r12). Main: the hg fixture lane
  98/98 on the MacBook after aff81b23b.
- RED on Linux (adacachy, load 35-41, release 481d7abef, r8): clone-rev ("bad HTTP status line") and stream-clone (1,500 s
  step limit), the daemon killed twice in vcs_http.rs:850 -> OWNER w-bugs (inbox/w-bugs-from-w-interop-http-spin.md).
  19 rows green there; ssh-clone/ssh-pull/ssh-push not reached (the run's scope was SIGKILLed from outside at 69 min).

### git (ci/interop/git-matrix.sh, 27 rows): 26/27 on the v2.0.0 cut; git/git whole RED
- Last run (macOS): big Studio, release 1a35ab091, git 2.50.1 (Apple Git-155), git/git cut at v2.0.0: 26/27, spins 0.
  Green: push-all, push-all-ssh, ls-remote, clone, fsck, same-heads, log, log-graph, blame, diff, show, checkout-old,
  branch-push, tag-push, clone-b, merge-push, pull, rebase-push, fetch-prune, tag-delete, shallow-clone, partial-clone,
  partial-blame, ssh-clone, ssh-push, ssh-fetch.
- Also: the v1.0.0 cut 27/27 on Linux (adacachy, release 481d7abef, r8, git 2.56.0, with --vcs-store).
- RED deepen ("bad pack header"): deepen itself works on a fresh repository for N 1..100 (r5), so it follows the tag-pack
  defect -> OWNER w-git (item 1); w-bugs told.
- RED git/git whole (f7de81456940, 1,019 tags): A/B r6 on 9b46d364f, every whole clone "repository corruption on the remote
  side"; bisected (r9) to its 1,018 annotated tags of commits. On main's 81dc7ca3b round (yours): stock_git_verbs red,
  push-whole refusing jch/next/seen on PastRoom (green_ready.rs:347) and a master "cannot lock ref" after -> OWNER w-git
  (item 1). The tag-kinds test is green (A-836, 880785755).
- Windows (git, hg, svn): main's, run by w-k90-win (main 01a1ff2e, 14:31).
Waiting: w-git's fix; then main reruns git/git and the git matrix, and the part closes on that evidence.
- 2026-11-22 ~02:45: main moved w-bugs' two rows of my part to me (w-bugs told, inbox 0f7a2a70d):
  1. git matrix deepen: main reruns it on 81dc7ca3b (A-855); if red, red test first, fix, land.
  2. HTTP edge spin under hg on loaded Linux (vcs_http.rs:850): diag branch diag-measurer-w-interop-httpspin
     (e03bfc259, 6d2ed15ef): DIAG timing of hg_http::begin (wall/cpu, whole vs streamed, the query) and of each streamed
     turn (cpu, steps, longest step) in hg.rs; ubuntu-latest, CPUs oversubscribed 2x by busy loops, hg's whole history,
     hg-matrix STEP_LIMIT 1500. First push failed in setup (rustup cargo-fmt conflict) -> components as ci.yml. Lead:
     hg_http::begin runs in one poll (a getbundle's changeset set for clone-rev, the store listing for stream-clone).
- LEDGER UPDATE (2026-11-22 ~03:55 PST): git matrix on the v2.0.0 cut is 27/27 -> that row CLOSED.
  Last green: main's r11, main 257f19ebf (after w-git's A-857), release, the MacBook, Apple git 2.50.1 (Apple Git-155),
  `env -u GIT_CONFIG_COUNT`, PUSH_REFS='v2.0.0^{commit}:refs/heads/master', STEP_LIMIT=1200: every row green, deepen
  106 s, partial-clone, partial-blame, ssh-clone, ssh-push, ssh-fetch included. (deepen closed earlier by A-855 at
  81dc7ca3b; branch-push/tag-push/merge-push/rebase-push/fetch-prune/tag-delete/ssh-push PastRoom closed by A-857.)
  Still open on the git side: git/git whole (f7de81456940, 1,019 tags), w-git's pack-size piece.
- Also landed today for the wall (main's Linux/lint keeper role while w-lint is unreachable): 3253e2035 (store_root
  st_dev), 8673d528a (fuse::serve split + hangup readiness wait), 07af60280 (vendor/rustfmt.toml), 0fde44ef2
  (recovery.rs unused instants). Queued after the spin repro: bound recovery.rs's three content-scrub waits (main's
  ruling 03:45: progress-judged, window from the daemon's cadence, a typed failure that prints what it saw).
- LEDGER UPDATE (2026-11-22 ~04:30 PST, from main 01a20182):
  - git/git verbs GREEN: git_correctness stock_git_verbs_on_a_real_repository_match_stock_git 25/25 at main
    257f19ebf (main's r11, the MacBook, git/git f7de814569, Apple git 2.50.1, 2,072 s).
  - svn HTTPv2 against stock svnserve GREEN: 1/1, macos-latest, svn 1.15.0 (CI 45021179639, main 272513fe4).
  - Still open: git/git whole (main's run going; then B's pack reuse, w-git); hg's whole-history push (w-hg's
    admission fix (a): CI 45020211733 refused a manifest delta PastAdmission on all three jobs), the spin judged after.
- Linux keeper today, also landed: a98ac2d21 (virtiofs vhost_form IpcError), ecc490d91 (confined_spawn test gate),
  0422eef65 (slates-cli Linux targets: HeldMount::unmount, vm/mod.rs process_wait module + NoLine; both HeldMount FUSE
  tests 2/2 under SLATES_TEST_CLI=1, run 45022002841), feb59936b (shards.rs IpcError). In test: e6b6f6953 (recovery.rs's
  three content-scrub waits judged on progress, typed Stalled; diag-measurer-w-interop-waits).
- LEDGER UPDATE (2026-11-22 ~05:45 PST):
  - Windows wall rerun 45023572827 (read from logs, not the job status): windows-11-arm clean; windows-latest fails only
    on crates/git/src/store/encoding.rs:677 `fn reused` cognitive complexity 11/10 (w-git's A-859 B), which keeps
    slates-git and its dependents unlinted there. descriptor_raise Windows fix landed: 37649b1d5 (main d28e7672c).
  - hg whole-history push after w-hg's (a) b624f67d6: CI 45024065064 (main d28e7672c), refused on all 3 jobs;
    push_need_admitted 3, give-up line 1, typed refusal 0, spins/kills 0/0. The arithmetic: x86 left = admitted - need
    exactly (61,144 / 36,771), so the begin's need is short of what later steps keep (w-hg's (i)); arm's need was
    7,164 B past the ceiling and answered the bare PastAdmission. Spin not judgeable (repository stayed empty).
  - (ii) LANDED ec18aaccb (main abcadd753): Waited::PastCeiling, typed PAST_CEILING words from both hg wait callers;
    ceiling = min(budget capacity + arena claimable - headroom, whole snapshot slot) (agreed with w-git); need_of
    refuses keeping + Intake::widest_full_text past the ceiling (w-hg's bound). 4 reds, each red against the old code;
    slates-server vcs_share:: green_ready hg_push mercurial 67/67 on macOS arm64.
  - Per main 05:05 (CLAUDE.md §8): no more CI, diag pushes or platform/lint checks from me. The hg whole-history
    rerun waits on w-hg's (b1); its diag branch is local and unpushed (worktree w-interop-httpspin, 3b11e1771) for
    main to push. Still open: git/git whole (w-git's pack-size piece); hg whole-history (w-hg's (i)/(b1)).
- LANDED 695c62a4b (2026-11-22 ~06:15 PST, main 01a20182's order of 05:47, moved from w-git):
  git_push::tests::t_goal93_a_clone_answered_before_its_reach_sets_are_derived_is_whole under load was the test's
  shape, not a stall. Red alone at load ~33: upload/tests.rs's `answered` spent its fixed 4,096 steps with 131,053 of
  164,196 bytes out; every step is a quantum and at least one unit of the pack (Fragments / Upload::advance). Now
  `answered` and `fetched_with_counters` drive to Written::End via `written_to_end`, failing only after 60 liveness
  intervals with no byte and no pack-counter movement (Stalled-style message). Load 39-47: 5/5 alone; git_push::
  vcs_store:: 153/153, 152/153. Seen meanwhile, w-git's: t_a752's A-783 assert "960 turns for 8081 quanta" fails ~1 in
  3 alone at load ~40 (git_push/tests.rs:2822, turns*10 < quanta).
- LANDED 35ba1403c (2026-11-22 ~06:30 PST, main 45f0abeba; main's order of 06:13, the sibling sweep after 695c62a4b):
  upload/tests.rs: one progress judge (Judge, 60 liveness intervals with nothing shown changing) for every paced drive:
  answered/fetched_with_counters, the A-745 test's in_turns, `encoded` (units via test-only git_encode::units_done,
  versions derived/encoded), `run_command` (bytes); STEPS removed. t_a752: the load ratio `turns * 10 < quanta`
  (red: "960 turns for 8081 quanta", 1 in 3 alone at load ~40) replaced by: units >= files, turns > 1, more_quanta moved,
  ceiling and budget bounds, and a fetch of the head holding every object both pushes brought. Load 41-47: t_a752 4/4
  alone; git_push:: vcs_store:: 153/153 twice; check --tests clean on the merged main.
- LEDGER UPDATE (2026-11-22 ~11:00 PST, main's reads at 10:41):
  - hg whole history: CI 45035748539 (b61a5934f) 17/24, push-all PastAdmission at Manifests; CI 45037561866 (89d75e30b,
    w-hg's manifest fix) 20/24 on all three legs, push-all PASS (515 s arm, 797/764 s x86), peak RSS 5.8 GB; the spin
    is back with the whole history (4 spins and kills a leg, vcs_http.rs:850 and vcs_ssh::hg::streamed_turn), red
    clone-rev/stream-clone/ssh-clone: w-hg's next piece. ssh-push's red was the harness's.
  - LANDED f3d43a944 (main ed6d6efc2): hg-matrix.sh ssh-push from its own working copy (`a` cloned on disk into `f`),
    never ssh-clone's `e`. Focused: debug slates, hg 7.2, 60 changesets: 24/24; ssh-clone forced red: old row FAIL
    "cd: e" at 0 s, new PASS.
  - git/git verbs at 2acbba249 (main's r17): 25/25 (2,847 s). git/git whole still red (mirror clone killed past 120 s;
    w-git's CRC32 reuse).
  - svn: an old kiln r3 (binary 1a35ab091, pre-d843d2325) red revprop-http, stale; ledger 33/33 stands.
- LEDGER (main, 2026-11-22 ~13:00): hg matrix over Mercurial's whole history (57,054 changesets), stock hg 7.2, HTTP
  and SSH, CPUs oversubscribed 2x: 24/24 on ubuntu-24.04-arm and ubuntu-latest x2, CI 45065911852 at main 7ced987e6
  (w-hg's clone-spin fixes); spins 0/1/0, no kills; ssh-push 5-6 s. Open on that row: peak RSS 5.8 GB (w-hg's next),
  the head-of-line wait (w-hg's staging).
- LANDED 951be1217 (2026-11-22 ~13:35 PST, main 7240125cf): vfs Overlay::observe answers a gone base directory's
  first use after recovery from its node (A-833's lazy reopen had made recovery.rs's gone-directory test red on
  main); Overlay::reacquire never records a directory gone on EMFILE/ENFILE (main's ruling). Bug note
  docs/bugs/2026-11-22-overlay-gone-base-directory-first-use.md; GAPS closed. Reds: the recovery test, two vfs tests.
  recovery target 59/60: a_bursts_extents_go_back_to_the_system_once_its_volume_is_gone fails identically on
  unchanged main ("63 MiB before, 1364 MiB after, for a 256 MiB burst"), reported.
- Disk: deleted w-interop-ceiling/target (6.0 GB); no other target of mine.
- LEDGER (main, 2026-11-22 ~14:00): svn matrix, stock Subversion (Ubuntu apt; Homebrew), svn:// and HTTPv2, fixture
  dump: 33/33 on ubuntu-latest, ubuntu-24.04-arm and macos-latest, every route exit 0; CI 45076697206 at main
  cdad28748's base. Linux joins macOS for svn (beside hg 24/24, CI 45065911852).
- LANDED 80d62a953 (2026-11-22 ~15:00 PST, main 41eabe8f8): mem ChunkArena::shrink_trading, used by vfs
  Store::release_idle: a wholly free extent kept only for the headroom is traded for the smallest that keeps it (a
  256 MiB burst's 1 GiB extent held after the destroy, now 16 MiB). recovery's burst test now measures the pool by its
  own pages (content object + arenas' held extents), not process RSS (1.0 GiB of the test's own freed large blocks).
  Red since 362bd8c39; reds: the arena unit test and the burst test with plain shrink. recovery 60/60. Bug note
  docs/bugs/2026-11-22-a-shard-kept-a-1-gib-extent-for-10-mib-of-headroom.md.
- NEXT (main's assignment): (b) the idle heap give-back: main's r41 separate daemon held ~1.3 GB heap resident against
  31-60 MB live.
- (b) DROPPED (main, after my report): r41's "1.3 GB heap resident" was the heap row counting 12 large blocks' spans
  (1.27 GB mapped, 13.7 MB written); malloc held only 26.9 MB past its live blocks; pressure relief already rejected.
  r15 (git/git v2.0.0 cut): 327.4 MiB after push, 365.9 after clone, bound 177.7. Ada's 2.1 GB = hg clone-row rss
  2159 MiB (w-hg).
- LANDED cf9a18a87 (2026-11-22 ~16:30 PST, main b79b54350), (b1): memory report `heap` = system allocator alone,
  new `large` row = mapped blocks (spans reserved, written pages resident). Red: verbs::tests::
  the_memory_report_counts_a_large_blocks_written_pages_never_its_span. Note
  docs/bugs/2026-11-22-the-heap-row-counted-large-blocks-spans-as-resident.md.
- NEXT (main's assignment): (b2) name the live large blocks by size from the tracked table, match them to their
  with_capacity sites, size each from the work (Windows charges commit for them).
- LANDED ad5cd3250 (2026-11-22 ~17:45 PST, main 1ce8a383a), (b2): the partition's lease-expiry wheel grows with its
  leases (rt Wheel::growing); two 595 MiB per-shard reservations gone; an idle two-shard daemon's `large` row 12 /
  1,298,595,840 B reserved -> 7 / 12,353,536. Red: slates-db --test lease_wheel (201,326,592 B mapped before, 0 after).
  Note docs/bugs/2026-11-22-each-partition-reserved-a-lease-timer-for-every-volume-it-could-hold.md.
- Open for main: r74's ~120 MB footprint past live (heap reserved 612 MB vs 111.7 MB in use); I sent the
  top/vmmap/lldb malloc_zone_pressure_relief check; a give-back is a piece only if it releases ~100 MB.
- LANDED b267fe9fe (2026-11-22 ~18:00 PST): BENCHMARKS measured-and-rejected, an idle heap give-back (relief
  releases 0 at every size; MallocSpaceEfficient 515 -> 3 MB at 5-8x churn cost; main's ruling (3)); GAPS under w-svn's
  import: the rejection, and OPEN upstream: the import churns ~500 MB of small blocks (r80: MALLOC_SMALL (empty)
  235.0 MB dirty), owed a bounded working set per push (w-svn's).
- LANDED (2026-11-22 ~20:30 PST), main's lint wall at 6b36e0269, one commit a crate, fixed by reading (no clippy run
  here, §8): vcs cfe2ffebe (content.rs test split, complexity 12/10), hg 3abcd0096 (render.rs rows_a_step checked_div),
  mem 5cf62a3a4 (arena.rs grow saturating_sub; the deny is crate-wide, no Windows-only cfg found). Earlier: every error
  in nightly 45017186325 and the ee1c9005b jobs already fixed at 96e6f2170. main reruns the wall after w-svn's seven.
- LANDED 414925522 (2026-11-23, main eda405ddc): svnsync over svn's HTTP edge. (A) DeltaV v1's labelled VCC answers
  the labelled revision's properties (site Request carries Label; `labelled`). (B) replay-report served (session URL
  old syntax, !svn/rev/REV 1.8 syntax) by dav::report_replay::ReplayWalk: the svn:// Replay a call at a time into
  Drive::replay, one path, sliced. Reds: deltav_v1_a_labelled_vcc_..., a_replay_report_answers_..., a_replay_report_is_
  refused_... (501 before). svn --lib dav:: 101/101; server vcs_http::svn::tests 8/8. OWED (main, stock svn): svn_interop
  use test http-v1 revprops and http svnsync vs svnserve; an_svnsync_measured DAV leg. w-svn told first (C2 untouched).
- LANDED 6b1aab5da (2026-11-23, main 0566c9afa), A-874: a landing's presentation outlives its presenting client and
  goes with its volume (main's ruling (1)); R10's three-step CLI grant flow had met "presentation 1 not found" since
  076746072's reclaim at hang-up met AUD-29-07. Reds: client --test presentation (replaced the old-rule test), server
  presentations a_presentation_goes_with_its_volume, cli session-grant; bound/A-779 held. Bug note + design + GAPS.
- LANDED 0352bbf2a (main 75492a979): xtask Anchor::never_up names the anchor's exit and its whole log (the tracer red's
  diagnostic, permanent). Red: a_start_that_never_comes_up_names_the_anchors_exit_and_its_whole_log.
- READY for main (§8): diag-measurer-w-interop-tracer at c676b6e37 (unpushed): the tracer unit test 20x on ubuntu as
  the lane runs it. Then fix (2) from what the diagnostic names.
- Seen, not mine: slates-api contract_history test red on main (versions 58/59 written "58 (A-795): ").
- LANDED 414925522: svnsync over HTTP (a Label on the VCC names its baseline; replay-report at the session URL and
  !svn/rev/REV through dav::report_replay::ReplayWalk). Reds named in GAPS.
- LANDED 112e694e7 (2026-11-23): (B)'s one difference (the mirrors' UUID line) was the harness's. Stock svnsync never
  sets a mirror UUID, so mirror_dump_of now sets MIRROR_UUID, as svn-matrix.sh does. The import and the HTTP edge were
  checked and report the dump's UUID. Owed to main: rerun (B) svnsync over http, and the http-v1 revprops row.
- Waiting: main's tracer CI diagnostic for fix (2).
- LANDED 71c2f07a7 (red 3bb5e53b1), 2026-11-23: (B)'s rerun r12 left revision 0's Prop-content-length 221 against
  220. The line filter on svn:sync-* had kept the length headers, and the source URL differs per leg. The mirror's sync
  revprops are now deleted (svnadmin delrevprop) before its dump, which is compared whole.
  a_mirrors_dump_is_the_same_whatever_url_it_was_synced_from: two stock URLs, one repository. Owed to main: its red
  and green (no svn on the MacBook), then (B).
- READY (A-875, 2026-11-23; the Node SDK on Windows, moved from the Windows worker's queue): fix d2753797b on the
  local branch w-interop-a875, unpushed until green. On Windows the bridge signals Node through a named pipe that
  async.mjs opens by name; Node adopts no Windows socket by descriptor (libuv uv_guess_handle). Diags for main to push:
  diag-measurer-w-interop-node-win-red 52241bd79 (main + workflow) and diag-measurer-w-interop-node-win-green
  cde9c1261 (fix + workflow), windows-latest. The Windows code has never been compiled; the green run is its first
  build. On green: merge main, rerun focused tests, push. Owed: windows-11-arm; a test that a reader from another
  process is refused.
- LANDED 62d22aefe (A-875), 2026-11-23: on Windows the Node SDK opens its completion signal by name, a named pipe the
  bridge nudges, admitting only this process's reader. Red 45225292920 "Unsupported fd type: UNKNOWN"; with it,
  45230459274: ipc 8 of 8 (intruder test included), the addon builds, and the async lifecycle gets past its pipe.
  Node 4 of 8 pass; the other 4 are refused BudgetExceeded at their first create (the Windows daemon's sizing,
  w-win2's). Owed: main's SDK lane rerun after that, then windows-11-arm.
- LANDED 12a17cd37: GAPS records svnsync over HTTPv2 (r21, 0 differences over git-2000) and http-v1 revprops (r254)
  as proven by use.
- LANDED c4262e06e (red 756ba95eb), 2026-11-23: the tracer start red (CI 45235122249, 40 ms in, "the anchor is still
  running"). A start's wait counted the instance's processes by pgrep alone and gave up on its own running strace. Now
  it counts its anchor while it runs (InstanceWait::look_owning), and a refused start names pgrep's answer and the ps
  rows (instance_listing). Why pgrep missed is not known; the next miss will say. Owed to main: the conformance lane on
  ubuntu, and clippy for xtask and cli's tests.
- QUEUED (main's r110): A-645 (a) and A-681 svn runs on the big Studio.
- LANDED c40775ea2 (red c5e705502), 2026-11-23: svn use-test harness faults from main's r202. info -R entries are
  compared in text order (stock lists them in APR's freshly seeded hash order), and tree_of holds a symbolic link as
  "link TARGET" (git-2000's IsADirectory). GAPS: A-645 (a) by use (r202; the long-history test closed by A-877
  c1da780ec per main's bisect r378, green 3/3 in r351), and both matrices 66/66. Owed to main: rerun (d) over HTTP.
- READY 54e4a9a4c (main pushed it: run 45316568372): goal 93's Linux counts, the git and svn matrices (svn over both
  routes) on ubuntu-latest, unloaded, against release slates, datasets fetched in the job. hg's Linux rows are
  arena-19's (24/24). When the rows come back, record them in GAPS' per-platform counts.
- LANDED 253c5d68f, 2026-11-23: goal 93 perf harness. crates/cli/bench/interop_speed.sh runs the three harnesses
  interleaved, with load and per-server-kind peak RSS and CPU sampled; git_scale gains stock-http (git http-backend
  under Apache, httpd in its own session). BENCHMARKS has the entry's shape, NOT YET RUN: main runs it on the big
  Studio. mod_dav_svn is absent there.
- WAITING: r546 (the svn use test over HTTP at c40775ea2); svn on Windows waits on Ada's go.
- LANDED a00650fe2: GAPS records Linux's interop counts (git 27/27, svn 33/33 on both routes, hg 24/24). Goal 93's
  Linux counts are closed.
- LANDED 487baa195 (red adda1f16e), 2026-11-23: the svn use test's command waits block on the child's exit (no
  stretched 20 ms poll), and each verb prints its time and each leg's share. r546's git-2000 round had been killed at
  5,400 s with nothing printed. Owed to main: the sizing run (every verb but blame, then blame at one sample), then
  git-2000's rerun with its bound stated. Blame is 155,904 commands at 16 samples.
- LANDED b16224d1d: blame reads the files each sampled revision changed (main's ruling). READY 1a3f1079b
  (diag-measurer-w-interop-svn-sizing): the svn use test over HTTP with git-2000.dump on ubuntu-latest, stock svn 1.15.0
  built in the job. It sizes the bound.
- LANDED a51b627f5, 2026-11-23: r592's slates git and svn legs failed every step because the harness's anchor had no
  --vcs-store. Now a failed step or a setup-refused server fails the harness and the round loudly, and hg's empty
  optional rows are gone. Owed to main: rerun the round.
- LANDED b0d738c6f: blame skips files added without a source (the r1 import). LANDED 489d3f19d: git-2000 use test's
  bound is 1,800 s (sizing run 45330574435, 900.37 s).
- LANDED f6ef1b034, 2026-11-24: round 2 of the order-of-magnitude record in BENCHMARKS (r655). git is 7.6-14.2x and hg
  up to 9.2x slower than stock on whole-history transfers; svn is blocked by slates' import BudgetExceeded (w-svn). The
  harness now checks git objects against what the push sends, prints no line for a step a server doesn't run, samples
  `hg -R serve`, and leaves no stray git-daemon. Owed: round 3 after w-svn's import fix.
- LANDED 886323342: a check that finds served data unlike the source (DIFFER/MISSED) fails every harness, and git refuses
  an empty source. LANDED 6ea0ceebe: round 3 in BENCHMARKS (r811): svn at parity, git and hg 5.6-12x slower on whole
  histories, git fetch and shallow fast on run 1 then slow (w-git). LANDED 9f3c3ad80, 2026-11-24: the git harness keeps
  status --json after each slates push, fetch and shallow, and prints w-git's encode and derive counters. Waiting:
  r865 (git-2000 svn use leg, rerun after the runner restart) and main's git-leg run at 9f3c3ad80.
- LANDED 21b8b5311, 2026-11-24: the git harness keeps status before and after every slates clone, with w-git's full
  counter list, records each clone's first packet and first pack bytes, and with SAMPLE=1 profiles one more slates push
  and clone (macOS sample, 30 s from 10 s in) apart from the timed runs. This is for w-git's clone and w-svn's A-900
  check. Waiting: main's git leg at 21b8b5311, and r865.
- LANDED 2026-11-24/25 (docs): BENCHMARKS rounds 3 (r811), 4 (r870), 5-6 (r935/r940), the svn use git-2000 green
  (a0c46b705), and two loaded MacBook rounds (ed71ac0be, f8fe97e5e; loaded points, slates against itself). GAPS:
  Linux svn 26/33 (A-760 let-go base) then 33/33 with c0ca9df03; macOS hg P5 results.
- LANDED 21b8b5311, 9f3c3ad80: git harness counters, first bytes, SAMPLE=1 profiles. LANDED 67ec37368: the sampler
  matches by --instance; hg skips incrementals after a failed fill or clone; hg stream counters and transfer lines; git
  position-cache counters.
- Stopped 2026-11-24 my two stray waiters on the big Studio (70406/70413 and 71816/71822).
- NEXT (main's order, 2026-11-25): one BENCHMARKS change for tonight's rerun once main sends its numbers: the hg leg
  at 2ed3eb139; the six-push loop (2 of 9 full pushes refused UnknownDeltaBase, i18n/da.po revs 103 and 105); P7
  again with the landing stage counters; and the void clone, void because main's vmmap paused the daemon and the
  anchor killed it. Nothing of mine is running anywhere.
- LANDED 8a03eb239: the night's rerun record (loaded). LANDED b2888af84, 2026-11-25: crates/cli/bench/hg_stream_compare.sh.
  The hg stream's 2x, named at r400: slates writes revlog chunks uncompressed ('u', where stock writes zstd) and
  writes split revlogs (.i+.d, where stock keeps them inline). It also serves stream v1, where stock serves v2. Sent to
  w-hg (inbox/w-hg-from-w-interop-stream-2x.md) and main; the fix is w-hg's.

## 2026-11-25: svn HTTPv2 revprop PROPPATCH (main's piece off w-svn's queue): already fixed, nothing landed
- `stock_svn_over_httpv2_answers_as_stock_svnserve_byte_for_byte` passes on main b2888af84 against stock svn 1.15.0
  (1 passed, 65.42 s, not skipped; the revprop set/get/list/delete steps match svnserve).
- Main's report at b61cdf8d1 (E200007, no PROPPATCH route on `!svn/rev/N`) was fixed by d843d2325
  (2026-11-21 23:46 PST). I told main and w-svn; the debug target is deleted.
- Next: the A-911 arms A/B record when main sends it.

## 2026-11-25: hg stream chunks as stock's (main's ruling (a)), and A-911's record: LANDED
- 70fa2080f (commit 5114fd09e): slates_hg::revlog_chunk, the one chunk codec. chunk/chunk_len follow 7.2's
  revlog.compress with zstd at level 3 and the 50-byte floor; decode reads every kind 7.2 reads; inline uses
  _maxinline 131,072 and never the changelog. render and Streaming now use it: a count pass sizes each chunk
  compressed, and a send pass writes it held to that length. revlog-compression-zstd is required. Status counters:
  vcs_store.hg_stream_compress_count_ns, _send_ns, _send_plain_bytes, _send_stored_bytes.
  r400: 99 files and 466 KB against stock's 102 and 470 KB (0.97x, 0.99x; was 195 and 813 KB). Stock hg verify clean.
- 7d4257124: BENCHMARKS, A-911's three arms. B lands; C (4x the slots) measured and rejected.
- Left: main runs the two passes' CPU on hg-src and the 57k. w-hg's (b) keeps chunks stored from arrival and drops the
  per-stream compression. The changelog's generaldelta flag (stock 7.2 writes a new changelog without it) is owed, in GAPS.
- 29221d5ab: the changelog without generaldelta (header 0x00000001; each delta against the revision before, its base the
  chain's start; any other delta: no stream). Red: the render test's header check. hg_stream_compare.sh now compares
  headers: at r400, 0 of 98 differ. GAPS closed. Streaming::sized is named owed to w-hg's (b).
- 35f8a25b5 and 614fc9cad: BENCHMARKS, the 57k hg clone's memory from what_holds (in process; the harness's hg leg
  supersedes it).
- Left: main's queued run of the 57k stream's compress counters. Nothing else open.
- ad36e5f09: hg-matrix.sh's evolution rows (evo-repository, evo-amend-push, evo-rebase-push, evo-clone, evo-verify,
  evo-markers-back): 6 of 6 against stock hg 7.2.4. The same run's merge-push and rebase-push were refused
  UnknownDeltaBase on manifest 41172a1e, a manifest base carried earlier in the same push. Sent to w-hg (theirs) and
  main. Logs are kept in w-interop-scratch/hg-matrix-work/logs until w-hg has read them.
- 387322d5c: GAPS shows hg-matrix.sh 30 of 30 at 0c4bd26fd, after w-hg's d33fc0b64.
- 44db3dc17: BENCHMARKS, the 57k hg push A/B and the hg leg at 608930048.
- f5b283016 (branch w-interop/hg-matrix-ci): the hg matrix CI job, pushed by main as diag-measurer-main-interop-linux-6
  (2026-11-25 03:31 PST). Waiting for main to send results; any failed leg's row log comes back to me.
- The hg matrix on CI is closed: run 6 passed Linux 30 of 30 on both arches (d2b06267b); run 8 (45624253901) passed
  windows-latest too, after ade67baf3 (the workflow's hg path) and 0e73ff11d (evo-repository's slates path). GAPS
  updated at 19cc73c9f.
- BENCHMARKS entries landed for bench7: the svn leg and the hg store-wait split (f8d28d2f8), P7's true F (b42a4bbb6,
  fed0b8164) and its fourth arm (e2dee55c5), and the git leg (b54e8a361) with its derive_behind A/B (e03925040).
- Nothing open. Branch w-interop/hg-matrix-ci (diag only, never main) stays local.
- Run 9 (45644433352): hg passed all three runners, svn all four legs, git both Linux runners; Windows git was 23 of 27
  on the SSH rows. Fixed by 9099f5055 (landed 8eac5188a): GIT_SSH_COMMAND quotes its paths, and every matrix prints
  rss=unmeasured where ps lists none. Red on the MacBook with a backslash work directory (23/27), then green (27/27).
  Branch w-interop/hg-matrix-ci, recreated at 80eccadbd, handed to main for interop-linux-10.
- 373d90ee4: BENCHMARKS, the 57k hg clone at 7a9cb385e (43.150 s) and P7 closed.
- Disk freed: 2.8 GB of matrix scratch and 3.0 GB of target. git/git up to v1.0.0 is kept at
  ~/.local/state/w-interop/git-v1.0.0.git (~/.cache/main-rounds was wiped).
- Run 10 (45944507454, interop-linux-10 at 80eccadbd): every leg green, exit 0. git 27/27 on ubuntu-latest,
  ubuntu-24.04-arm and windows-latest; hg 30/30 on all three; svn 33/33 on both Linux runners over svn:// and HTTP.
  GAPS records it at 1f97bdd05. Main's log: ~/.local/state/main-01a20182/rounds/interop-linux-10.log.
- FREE: nothing open (inbox/main-from-w-interop-free.md). svn on Windows waits on Ada's go; r110's rerun is main's.
- 2026-11-27, main's TSan-lane piece: part 1 (client re-hold helper) cd7d8c96c; items 1 and 2 of the spawner red (the
  gate, delivery's CLOEXEC opens) a06460d8d; item 3, A-931 (an anchor's held sockets close-on-exec, handed on to the
  daemon's child alone; red in diag run 45993337450) 5f0089f85. The Linux runs are in run-requests.md for main.
- 8fc8a0210: A-931's siblings. Six CLI suites hand their serve sockets on in the child (support/hand_on.rs). Their
  runs are in run-requests.md.
- FREE (2026-11-27 05:00 PST): nothing open; inbox/main-from-w-interop-free.md rewritten. Waiting on diag CI 6 and 7's
  verdicts (main's).
- 2026-11-27, main's Windows reds piece: 3 (vcs_ssh step CPU on Windows from the cycles clock) and 2 (image read
  after a publish) landed e9a2ceab2; the TSan wedge line (judged instant in the end line) landed 8d2692e00, both in
  fedcbaf96. OPEN: red 1 (signed_work checkpoint in turns: hook choice asked of main) and red 4 (hg_import
  overlapped=0 on arm64: diag 6's arm64 lane, then a diag branch).
- Red 1 (signed_work waits for the checkpoint within the reply deadline) landed 0408a5b26. The spawner cost role (holds
  until refused; the parent prints the role's stderr and status) landed 2386b45f1. OPEN: red 4 (arm64 hg_import overlap),
  on diag 6, 7 and 8's arm64 lanes.
- 2026-11-27 08:09 PST: the Windows fleet red was not Windows-specific; it reproduces on the Mac. First bad 02bd0ec94 (main's
  A/B). A-932 landed 3665e42d9 (merge f8f8a33f0): a merge record names its green's lineage (format 5), so a holder makes
  a green standing alone at once. The sibling, a lone green adopted later as a root, is OPEN in GAPS (2d3a8cfe2) and is
  my next piece after red 2. OWED (main): the whole tests/fleet.rs on the Mac and the Windows lanes.
- 2026-11-27 08:09 PST: red 2 (store_tests clean restart, image (1, 2) against (0, 3)) is back on diag 9's TSan lane: the
  publish_shard in image_split did not publish the last let-go. Investigating now. Red 4's DIAG-LANDING
  instrumentation is still unpushed on w-interop/windows-fleet-diag.
- 2026-11-27 09:29 PST: red 2 landed: 899acf485, 9f78ac1f3, 125bbcce6, merged 588b7a653. It was a page-dependent count in the test,
  not a race: a 106,766-byte text spans two 64 KiB windows at a 4 KiB page. Its diag check rides main's next diag CI.
- 2026-11-27 09:29 PST: on battery (main's 09:28), no new builds.
  - red 4: diag branch w-interop/hg-landing-diag (DIAG-LANDING, merged onto 68e6fe9e3) is in its Mac check run; push
    it once that prints.
  - ssh patience test: fix committed locally, 8d027b59c in w-interop-ceiling (patch
    ~/.local/state/w-interop-logs/ssh-patience-2026-11-27.patch), not yet tested. Run its test once back on AC, then
    push.
- 2026-11-27 10:43 PST: landed f023f1537: the ssh patience control judged by the read's own answer (8d027b59c; diag 9 Windows
  x86_64), and the spawn cost role leaving a spawn's 3 stream numbers free under the system's cap (8e97eb178; diag 10
  macos-latest). Main's next diag CI confirms both.
- 2026-11-27 10:43 PST: red 4. The landings ran beside the import on Windows, but the overlap counter counts only an answer seen at a
  yield (main's read of runs 46045562251 and 46047367289: every landing waited at the hand-over, 27 to 56 us).
  Extended diag ac1c60ccd on w-interop/hg-landing-diag (the owner's sent stamp against the hand-over's start) is
  running as main's run 46051267769. If the answers are sent before the hand-over: rule (a'), count by the owner's
  stamp. OPEN after it: why Windows cuts a segment every turn while the Mac cuts every other.
- 2026-11-27 11:11 PST: red 4 landed: eb786dcee, merged 526859d1e (main's ruling (a')). A landing counts as overlapped when its
  owner sent the answer before the hand-over began (Landed::sent_ns, StoreHandle::land_stamped). The cause: a 4 KiB
  page makes the segment bound 512 KiB, so every turn cut a segment and no yield saw the answer. The test also runs at
  4 KiB now. Main's next diag CI confirms on Windows. OPEN: main's call on whether the segment bound needs a change
  for 4 KiB hosts; the A-932 sibling (a lone green adopted as a root) is my next piece.
- 2026-11-27 12:16 PST: A-932's sibling landed 8d0829e73 (adopted_root_founded; two reds first; merge set 79 of 79). GAPS row FIXED. Waiting on diag CI 11's reads (run 46057905828).
- 2026-11-27 14:28 PST: a914's placed Some(1) landed 0b7edb153, merged 7c46f75e2. A region read asks homes live first, each within a share of the budget; two fleet reds first. Siblings in GAPS, OPEN. Diag CI 11 confirmed everything else I landed today. Main runs a914 16 times with (C).
- 2026-11-27 15:02 PST: goal 93 perf harness (2)+(3) landed 08b5e80b6, merged c4d1c1bc0. svn_scale gains stock-http (mod_dav_svn, skipped loudly where absent) and slates-http. svn's commit and hg's pull are read back and digested across the servers. interop_speed runs all four svn servers. Smoke runs passed on the MacBook (debug). The release rounds are main's. Nothing open of mine.
- 2026-11-27 15:27 PST: concurrent clients on every A-699 harness landed f542574b3, merged 9727d1e98 (concurrent.sh: N = min(cores, memory / one probe's server growth); each client checked; wall, p50, max and peak RSS). Smoke runs passed on all three harnesses (MacBook, debug). Nothing open of mine. The large rounds are main's.
- 2026-11-27 18:20 PST: hg stream piece 2 (main's 16:23 order, rulings of 17:28 and 17:57) landed as two commits in one push: b4cf52374 (vcs Index::iter_range; fences keep their last key) and eb539f791 (hg rows_held, one range walk a log, a per-step bytes budget derived from text_bytes_a_step; index rows a run a step; next log from the count's sized list), merged c5862b6a0. 1,200-revision stock history over 48 runs: index reads 5,369 -> 449 (4.47 -> 0.37 a revision), index steps 1,249 -> 57. slates-hg lib 480/480, slates-vcs lib 159/159. Compaction (told main, no item): tiered_due Some(47) after the import, compaction_due None, and the import only seals. Next: cut 2, the kept rendered length, red first, when main starts it.
- 2026-11-27 21:14 PST: hg stream cut 2, the kept rendered length (A-937), landed 6d4e26887, merged 8731c3fc5. Sized rows (S + log number + rev, 21 B) and number rows (X) in the HgIndex, the head's totals as a field the fork copies. A push sizes its fork at land (after a re-base); a made changeset and an import likewise. A rebuild recounts (vcs_store::hg_sized, sliced, restarted on a swapped index), the stream answering 1\n until it ends. Refused::StaleLength. Tests: the 3-way oracle, reach, stale; t_cut2 import+rebuild; the edge's push-then-stream at count 0. slates-hg 483/483; server hg+vcs_store:: 290 passed, 1 ignored, rerun on the merge. BENCHMARKS has main's 343703bd7 round. Next per main: the data stage a run a step; why the index stage reads 524,131 on hg-src; the incremental push's 8.4×.
- 2026-11-27 21:30 PST: hg stream data stage a run a step landed e30a476d4, merged 5422cc567: a split log's chunks a run within the step's copy budget or room; 1 data step for 300 chunks on the stock history, from 301. slates-hg lib 484/484 on the merge. Seen: index reads 971 since cut 2 (449 before). Next: why the index stage reads 524,131 on hg-src (logs first), then the incremental push's 8.4×.
- 2026-11-27 23:57 PST: (1) a687 TSan red fixed, test only: d05202244, merged 88e5df72d. It compared sized rows by key across a recovery and read before the recount; now it waits for the recount and compares head and spans by value. 3/3 green. (2) the gathering's read charge (cache lines, StepCopy), the cross-log walk (numbers_onward) and the vcs lazy range merge (LazyRun, tables_meeting) landed 47b660bdd, merged 1eed2782a. Server layout: 27 index steps / 52 reads for 1,200 revisions, from 1,221 / 3,755. Measured (release): gathering steps p50 17.7 µs against a 1.66 µs slice, 84.5 ns a row: the row charge is low. Next (main's 23:39): a per-shard learned row cost, red first. Then the incremental push's 8.4×.
- 2026-11-28 00:45 PST: the gathering's learned row cost (render::RowCost, §4.17.1 rule; StepCopy row and clock; per-shard VcsStores::hg_row_cost) landed 54fb9a3ba + 1189819ad, merged 18a6e5c97. Red: 16,156 ns against a 1,660 ns slice; once learned, p50 1.3 to 2.5 µs against 2.4 µs (release). Owed: the derived first value is about 10× low. Next: the incremental push's 8.4×, logs first.
- 2026-11-28 01:52 PST: the row cost's first value measured at boot (slates_hg::gather_probe learned in stepped rounds; DaemonConfig::hg_gather_row_ns in the boot profile) landed 0bf1837a7, merged 0f5e9faee. Red at the old 640 B: p50 200,875 ns against 2,096. A fresh daemon's first stream test is on its median (the cold first step is 10 to 16 µs in debug). Release run requested in run-requests.md (the probe reads about 9x the online cost by my one pre-ruling run). GAPS has main's hg round 3 (the stream 3.18x; index runs after a push; the write path). Next: the incremental push's 12.2x, logs first.
- 2026-11-28 04:43 PST: the owed green build's let-go file texts asked a batch at a time (FilesAsk, Layout::waited_batch, green_ready; counted merge.green.materialize_text_asks) landed 8e4b66bbf, merged 3cc756df1. Red: 406 store asks for 201 texts; now 1 ask, 6 store asks. My first message to main gave wrong hashes (written beside the push); corrected at once. Waiting on main's hg round at 3cc756df1 to read whether materialize_wait_ns_most is still the largest. Sibling named, not taken: replica_build's one-a-time asks.
- 2026-11-28 11:24 PST: the let-go batch's two faults fixed, its stops counted, and the replica build's sibling taken (main's rulings of 04:44, 07:21 and 07:57): landed 6dbe6075a..ae9293f79 (2e5d1aa06 + ced798e60). The fixes: the waited revision's length now counts against the bound, and it leaves the queue. Counters: vcs.hg.text_batch_drained/_step/_room/_bound_bytes/_left_most; _past_bound and _held_asked, expected 0, read from the asked rows. Red: t_goal93_a_lines_batches_hold_to_their_bound_and_ask_no_text_twice (files a quarter of the shard's step). Green 201 texts in 51 asks; uncounted length gives 50 of 51 batches past the bound; queued waited revision gives 57 of 258 asked again. At 8 KB files a loaded debug shard's step was about 9 KB, and the step stopped 200 of 201 batches. Focused: server 104, hg lib 487, after merge 52, all rc 0. Hash sent to main. Waiting on main's hg round 3 at ae9293f79 for text_batch_*: if room binds, name the finding; decoupling stays closed unless step binds.
