//! One push over one connection (A-620's session, sans-io): its bytes in any pieces, against the
//! push held whole, with the push waiting checked between its reading and its verdicts.

use super::{
  ADVERTISED, HIDDEN, Repo, Scenario, advertisement, answer_to, checked_in_turns, git_policy,
  named, received, refs, scenario, scenarios, unbounded,
};
use crate::pktline;
use crate::receive::{
  Received, Refusal, Requested, Session, receive, write_hook_words, write_report_end,
  write_report_held,
};

/// The sizes of the pieces a session is fed a whole push in: a byte, a few, more than a packet's
/// header, and all at once.
const PIECES: [usize; 5] = [1, 3, 7, 61, usize::MAX];

/// What a session gave: its answer or refusal, and every byte it wrote.
struct Answered {
  /// The refusal that ended it, or what its answer received (`None` when it never answered).
  result: Result<Option<Received>, Refusal>,
  /// Every byte written.
  written: Vec<u8>,
}

/// Feeds `bytes` to a session of a push to `repository` in pieces of `piece` bytes until it is
/// checked or refuses, ends its input if neither, then answers it judged by git's policy.
fn fed_in_pieces(bytes: &[u8], piece: usize, repository: &Repo) -> Answered {
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut written = Vec::new();
  let mut checked = Ok(false);
  for chunk in bytes.chunks(piece) {
    checked = session.input(chunk, repository, &mut unbounded());
    if !matches!(checked, Ok(false)) {
      break;
    }
  }
  if checked == Ok(false) {
    checked = session.end(repository, &mut unbounded());
  }
  if checked == Ok(true) {
    checked = checked_in_turns(&mut session, repository).1;
  }
  let result = checked.and_then(|_| {
    let mut policy = git_policy(repository);
    session.answer(&mut policy, &mut written, &mut unbounded())
  });
  Answered { result, written }
}

/// Asserts that a session of `scenario`'s push, its refs advertised first and its push fed in
/// pieces of `piece` bytes, is checked as the last piece arrives, holding the pushed objects, and
/// once answered has written `whole`, the bytes of the advertisement and the answer to the push
/// held whole.
fn assert_checked_as_the_last_piece_arrives(scenario: &Scenario, piece: usize, whole: &[u8]) {
  let label = format!("{} in pieces of {piece}", scenario.name);
  let repository = Repo::from_pack(scenario.before_pack);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let refs = refs(scenario.before_refs);
  let mut written = Vec::new();
  session.advertise(&named(&refs), &mut written).unwrap();
  let pieces: Vec<&[u8]> = scenario.request.chunks(piece).collect();
  let (last, before) = pieces.split_last().unwrap();
  for piece in before {
    let checked = session.input(piece, &repository, &mut unbounded());
    assert_eq!(checked, Ok(false), "{label}");
  }
  assert_eq!(session.input(last, &repository, &mut unbounded()), Ok(true));
  assert_eq!(checked_in_turns(&mut session, &repository).1, Ok(true));
  let pushed = match received(scenario, &repository).unpacked {
    Some(Ok(unpacked)) => unpacked.objects.len(),
    _ => 0,
  };
  let objects = session.checked().map(|checked| checked.objects().len());
  assert_eq!(objects, Some(pushed), "{label}");
  let mut policy = git_policy(&repository);
  let answered = session.answer(&mut policy, &mut written, &mut unbounded());
  assert!(
    matches!(answered, Ok(Some(_))) && session.is_done(),
    "{label}"
  );
  assert_eq!(written, whole, "{label}");
}

/// A-620 (the session: one push over one connection, sans-io). Do: open a session on each captured
/// push's server, advertise its refs, feed it the push in pieces of 1, 3, 7 and 61 bytes and whole,
/// then answer it. Expect: not checked before the last piece; checked as it arrives with no end of
/// input asked, the delete's as its request ends (no pack follows it), holding the pack's objects;
/// the advertisement and the answer the very bytes the push held whole is answered with.
#[test]
fn a_session_fed_in_pieces_is_checked_as_each_push_ends_and_answers_as_held_whole() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let whole = [
      advertisement(&scenario),
      answer_to(&received(&scenario, &repository)),
    ]
    .concat();
    for piece in PIECES {
      assert_checked_as_the_last_piece_arrives(&scenario, piece, &whole);
    }
  }
}

/// Asserts that a session fed `bytes` in pieces, ended, and answered gives what receiving them held
/// whole gives: the same refusal and nothing written, or the same push received and its answer
/// written.
fn assert_as_held_whole(bytes: &[u8], repository: &Repo, label: &str) {
  let piece = 1 + bytes.len() % 7;
  let answered = fed_in_pieces(bytes, piece, repository);
  let mut policy = git_policy(repository);
  let whole = receive(
    bytes,
    &ADVERTISED,
    repository,
    &HIDDEN,
    &mut policy,
    &mut unbounded(),
  );
  let written = match &whole {
    Ok(received) => answer_to(received),
    Err(_) => Vec::new(),
  };
  assert_eq!(answered.result, whole.map(Some), "{label}");
  assert_eq!(answered.written, written, "{label}");
}

/// A-620 (the session against the push held whole, at every cut). Do: for every cut of each
/// captured push, feed a session the bytes before it in pieces, end its input, answer it, and
/// receive the same bytes held whole. Expect: the same refusal with nothing written, or the same
/// push received and the same answer written: a cut inside the request refused `Truncated`, one
/// inside the pack answered as git answers a short pack, the whole push checked before its input
/// ends.
#[test]
fn a_session_cut_anywhere_answers_as_the_push_held_whole() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    for cut in 0..=scenario.request.len() {
      let label = format!("{} cut at {cut}", scenario.name);
      assert_as_held_whole(&scenario.request[..cut], &repository, &label);
    }
  }
}

/// A-620 (a refused request ends the session). Do: feed a session a length that is not hex, then
/// a whole push, then end its input and ask for its answer. Expect: the first refused by kind at
/// its byte, the session done; the push after it not read, the end and the answer doing nothing;
/// nothing written.
#[test]
fn a_refused_request_ends_the_session_with_nothing_written() {
  let create = scenario("create");
  let repository = Repo::from_pack(create.before_pack);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let refused = session.input(b"00g0", &repository, &mut unbounded());
  let not_hex = Refusal::PktLine(pktline::Refusal::NotHex { at: 2 });
  assert_eq!(refused, Err(not_hex));
  assert!(session.is_done() && session.checked().is_none());
  let after = session.input(create.request, &repository, &mut unbounded());
  assert_eq!(after, Ok(false));
  assert_eq!(session.end(&repository, &mut unbounded()), Ok(false));
  let mut written = Vec::new();
  let mut policy = git_policy(&repository);
  let answered = session.answer(&mut policy, &mut written, &mut unbounded());
  assert_eq!(answered, Ok(None));
  assert!(written.is_empty() && policy.judged.is_empty());
}

/// Asserts that `scenario`'s push, fed to a session with `after` in the same piece and then more
/// bytes, is answered as the push alone is, and that nothing after it is read or written.
fn assert_bytes_after_are_not_read(scenario: &Scenario, after: &[u8]) {
  let repository = Repo::from_pack(scenario.before_pack);
  let alone = received(scenario, &repository);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let followed = [scenario.request, after].concat();
  let checked = session.input(&followed, &repository, &mut unbounded());
  assert_eq!(checked, Ok(true), "{}", scenario.name);
  let more = session.input(after, &repository, &mut unbounded());
  assert_eq!(more, Ok(false), "{}", scenario.name);
  assert_eq!(checked_in_turns(&mut session, &repository).1, Ok(true));
  let mut written = Vec::new();
  let mut policy = git_policy(&repository);
  let answered = session.answer(&mut policy, &mut written, &mut unbounded());
  assert_eq!(answered, Ok(Some(alone.clone())), "{}", scenario.name);
  assert_eq!(session.end(&repository, &mut unbounded()), Ok(false));
  assert_eq!(written, answer_to(&alone), "{}", scenario.name);
}

/// A-620 (bytes after a push are not the push's). Do: feed a session each captured push with a
/// flush, a pack's signature and other bytes after it in the same piece, then those bytes again,
/// then answer it and end its input. Expect: checked by the first piece; the answer the push alone
/// is answered with, nothing refused, and nothing more written.
#[test]
fn bytes_after_a_push_are_not_read() {
  for scenario in scenarios() {
    assert_bytes_after_are_not_read(&scenario, b"0000PACK and more");
  }
}

/// A-620 (a request of no command: `cmd_receive_pack` reads no pack and reports nothing). Do: feed
/// a session a lone flush, then answer it. Expect: checked at once, with no command and no pack;
/// received with no outcome; nothing written; the session done.
#[test]
fn a_request_of_no_command_is_received_with_nothing_written() {
  let create = scenario("create");
  let repository = Repo::from_pack(create.before_pack);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  assert_eq!(
    session.input(b"0000", &repository, &mut unbounded()),
    Ok(true)
  );
  let mut written = Vec::new();
  let mut policy = git_policy(&repository);
  let answered = session.answer(&mut policy, &mut written, &mut unbounded());
  let received = answered.unwrap().unwrap();
  assert!(received.request.commands.is_empty() && received.unpacked.is_none());
  assert!(received.outcomes.is_empty());
  assert!(written.is_empty() && session.is_done());
}

/// A-620 (the push waits checked, holding nothing of the caller's). Do: feed a session the hidden
/// push whole against its server's objects, end its input (an HTTP body's end comes before its
/// answer), then drop that repository and answer judged from a second copy. Expect: the end keeping
/// the push checked, holding the pack's objects and the hidden ref's refusal; answered from the
/// copy as the push held whole is.
#[test]
fn a_checked_push_waits_for_its_verdicts_holding_nothing_of_the_callers() {
  let hidden = scenario("hidden");
  let first = Repo::from_pack(hidden.before_pack);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  assert_eq!(
    session.input(hidden.request, &first, &mut unbounded()),
    Ok(true)
  );
  assert_eq!(session.end(&first, &mut unbounded()), Ok(false));
  assert_eq!(checked_in_turns(&mut session, &first).1, Ok(true));
  drop(first);
  let checked = session.checked().unwrap();
  assert!(!checked.objects().is_empty());
  let denied = checked.early.first().cloned().flatten();
  assert!(
    matches!(denied, Some(crate::receive::Outcome::Ng(_))),
    "{denied:?}"
  );
  let second = Repo::from_pack(hidden.before_pack);
  let mut written = Vec::new();
  let mut policy = git_policy(&second);
  let answered = session.answer(&mut policy, &mut written, &mut unbounded());
  assert_eq!(answered, Ok(Some(received(&hidden, &second))));
  assert_eq!(written, answer_to(&received(&hidden, &second)));
}

/// A connection's state as an edge's task keeps it between the bytes it is handed: the session
/// alone, owning its parts.
struct Kept {
  /// The session.
  session: Session<'static, super::HideRefs>,
}

/// A-654 (a session owns its advertisement and its hidden refs, so a caller keeps it across its own
/// steps). Do: make a session from an advertisement and a predicate that go out of scope at once,
/// keep it in a struct of the caller's, and feed it the create push in pieces of seven bytes
/// through that struct; then answer it. Expect: checked as its last piece arrives, and its answer and every
/// byte it wrote those of a session borrowing its parts.
#[test]
fn a_session_owning_its_parts_is_kept_by_its_caller_across_calls() {
  let scenario = scenario("create");
  let repository = Repo::from_pack(scenario.before_pack);
  let borrowed = fed_in_pieces(scenario.request, 7, &repository);
  let mut kept = {
    let advertised = ADVERTISED;
    let hidden = HIDDEN;
    Kept {
      session: Session::new(&advertised, hidden),
    }
  };
  let mut checked = Ok(false);
  for chunk in scenario.request.chunks(7) {
    checked = kept.session.input(chunk, &repository, &mut unbounded());
    if !matches!(checked, Ok(false)) {
      break;
    }
  }
  assert_eq!(checked, Ok(true));
  assert_eq!(checked_in_turns(&mut kept.session, &repository).1, Ok(true));
  let mut written = Vec::new();
  let mut policy = git_policy(&repository);
  let answered = kept
    .session
    .answer(&mut policy, &mut written, &mut unbounded());
  assert_eq!(answered, borrowed.result);
  assert_eq!(written, borrowed.written);
}

/// A-665 part 3 (git's `cmd_receive_pack`: its report, then `post-receive`, then its last flush).
/// Do: decide each scenario's push with `Session::decide`, then write its report held and its end.
/// Expect: the very bytes `Session::answer` writes for it.
#[test]
fn a_held_report_and_its_end_are_the_answer_written_whole() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let whole = fed_in_pieces(scenario.request, usize::MAX, &repository).written;
    let mut session = Session::new(&ADVERTISED, &HIDDEN);
    let checked = session.input(scenario.request, &repository, &mut unbounded());
    if checked == Ok(false) {
      let _ = session.end(&repository, &mut unbounded());
    }
    let _ = checked_in_turns(&mut session, &repository);
    let mut policy = git_policy(&repository);
    let mut written = Vec::new();
    if let Ok(Some(received)) = session.decide(&mut policy, &mut unbounded()) {
      write_report_held(&received, &mut written).unwrap();
      write_report_end(&received, &mut written).unwrap();
    }
    assert_eq!(written, whole, "{}", scenario.name);
  }
}

/// A-665 part 3 (git's `copy_to_sideband`). Do: write 300 bytes of a hook's words for a push that
/// asked for side-band-64k, and for one that did not. Expect: three band-2 packets of 128, 128 and
/// 44 bytes, the words in order; nothing for the push not multiplexed, whose words git sends to
/// its own standard error.
#[test]
fn a_hooks_words_go_to_band_two_in_gits_pieces_only_when_multiplexed() {
  let words: Vec<u8> = (0..300_u32)
    .map(|at| b'a' + u8::try_from(at % 26).unwrap())
    .collect();
  let multiplexed = Requested {
    side_band_64k: true,
    ..Requested::default()
  };
  let mut out = Vec::new();
  write_hook_words(&multiplexed, &words, &mut out);
  let mut rest = out.as_slice();
  let mut pieces = Vec::new();
  let mut relayed = Vec::new();
  while !rest.is_empty() {
    let len = usize::from_str_radix(std::str::from_utf8(&rest[..4]).unwrap(), 16).unwrap();
    assert_eq!(rest[4], 2, "band 2");
    pieces.push(len - 5);
    relayed.extend_from_slice(&rest[5..len]);
    rest = &rest[len..];
  }
  assert_eq!(pieces, [128, 128, 44]);
  assert_eq!(relayed, words);
  let mut none = Vec::new();
  write_hook_words(&Requested::default(), &words, &mut none);
  assert!(none.is_empty());
}

/// The objects `scenario`'s pack brings once read whole, none when it brings no pack or is refused.
fn objects_of(scenario: &Scenario, repository: &Repo) -> usize {
  match received(scenario, repository).unpacked {
    Some(Ok(unpacked)) => unpacked.objects.len(),
    _ => 0,
  }
}

/// A-719 (found by use: stock git's push of git/git, 607 MiB, ran its pack's checks in the step
/// that took the pack's last bytes, and its shard ran past the watchdog's window). Do: feed a
/// session each captured push whole, end its input if that did not read it whole, then make its
/// checks in turns that each end after one unit of work, and answer it. Expect: read whole, its
/// checks not yet made, when its pack ended; at least two turns an object it brought (each object is
/// read by fsck and by the walk's first pass; a complete push needs no propagation, and an incomplete
/// one's takes a turn a frame, A-722 part 4: the propagation ran whole in one turn, 57.9 ms at 100
/// concurrent v1.5.0 pushes); answered, and its bytes written, as the push held whole is.
#[test]
fn a_pushs_checks_are_made_a_turn_at_a_time_and_answer_as_made_whole() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let whole = received(&scenario, &repository);
    let mut session = Session::new(&ADVERTISED, &HIDDEN);
    let mut read = session.input(scenario.request, &repository, &mut unbounded());
    if read == Ok(false) {
      read = session.end(&repository, &mut unbounded());
    }
    let (packed, objects) = (session.is_checking(), objects_of(&scenario, &repository));
    let (turns, checked) = checked_in_turns(&mut session, &repository);
    assert_eq!((read, checked), (Ok(true), Ok(true)), "{}", scenario.name);
    assert!(
      !packed || turns >= 2 * objects,
      "{}: {turns} turns, {objects} objects",
      scenario.name
    );
    let mut written = Vec::new();
    let mut policy = git_policy(&repository);
    let answered = session.answer(&mut policy, &mut written, &mut unbounded());
    assert_eq!(answered, Ok(Some(whole.clone())), "{}", scenario.name);
    assert_eq!(written, answer_to(&whole), "{}", scenario.name);
  }
}

/// Deferred test site keyed by `ObjectId`, matching `crates/server/src/git_push/intake.rs`.
struct DeferredSite<'a> {
  repository: &'a Repo,
  kept: std::collections::BTreeMap<crate::object_name::ObjectId, Vec<u8>>,
}

impl crate::receive::Repository for DeferredSite<'_> {
  fn object(&self, id: &crate::object_name::ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self.repository.object(id)
  }

  fn holds(&self, id: &crate::object_name::ObjectId) -> bool {
    self.repository.holds(id)
  }
}

impl crate::unpack::Contents for DeferredSite<'_> {
  fn content(
    &self,
    _at: usize,
    id: &crate::object_name::ObjectId,
  ) -> Option<std::borrow::Cow<'_, [u8]>> {
    self
      .kept
      .get(id)
      .map(|bytes| std::borrow::Cow::Borrowed(bytes.as_slice()))
  }
}

impl crate::unpack::Keep for DeferredSite<'_> {
  fn keep(
    &mut self,
    _at: usize,
    object: crate::unpack::ObjectRef<'_>,
    hold: crate::Hold,
    admission: &mut crate::Admission,
  ) -> Result<(), crate::unpack::Refusal> {
    self.kept.insert(object.id, object.content.to_vec());
    admission.release(hold);
    Ok(())
  }

  fn release(&mut self, hold: crate::Hold, admission: &mut crate::Admission) {
    admission.release(hold);
  }
}

/// Verifies `batch` via `verify_unpacked`, settles into `session` and `site`, and records any first
/// verification error.
fn flush_deferred_batch(
  session: &mut Session<'_, &super::HideRefs>,
  site: &mut DeferredSite<'_>,
  admission: &mut crate::Admission,
  batch: &mut crate::unpack::DeferredBatch,
  deferred_error: &mut Option<crate::unpack::Refusal>,
) {
  let items = batch.take();
  if items.is_empty() {
    return;
  }
  let format = session.format();
  let room = admission.left();
  let verified: Vec<_> = items
    .into_iter()
    .map(|obj| crate::receive::verify_unpacked(format, room, obj))
    .collect();
  let (settled, err) = session.settle_deferred(verified, site.repository, admission);
  if deferred_error.is_none() {
    *deferred_error = err;
  }
  for item in settled {
    assert_eq!(
      item.placed.identity,
      slates_vcs::ContentId::of(&item.content),
      "precomputed BLAKE3 identity matches object bytes"
    );
    site.kept.insert(item.placed.id, item.content);
    admission.release(item.hold);
  }
}

fn settle_items(
  session: &mut Session<'static, &'static super::HideRefs>,
  site: &mut DeferredSite<'_>,
  admission: &mut crate::Admission,
  items: Vec<crate::unpack::Unverified>,
  deferred_error: &mut Option<crate::unpack::Refusal>,
) {
  if items.is_empty() {
    return;
  }
  let format = session.format();
  let room = admission.left();
  let verified: Vec<_> = items
    .into_iter()
    .map(|obj| crate::receive::verify_unpacked(format, room, obj))
    .collect();
  let (settled, err) = session.settle_deferred(verified, site.repository, admission);
  if deferred_error.is_none() {
    *deferred_error = err;
  }
  for item in settled {
    site.kept.insert(item.placed.id, item.content);
    admission.release(item.hold);
  }
}

fn drive_deferred_resolve(
  session: &mut Session<'static, &'static super::HideRefs>,
  site: &mut DeferredSite<'_>,
  admission: &mut crate::Admission,
  batch: &mut crate::unpack::DeferredBatch,
  resolve_target: u64,
) -> Result<bool, crate::receive::Refusal> {
  let mut clock = super::Ticking(0);
  let mut deferred_error: Option<crate::unpack::Refusal> = None;
  while session.is_resolving() {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    match session.resolve_turn_deferred(site, admission, batch, (resolve_target, quantum)) {
      Ok(
        crate::unpack::DeferredResolve::Batch
        | crate::unpack::DeferredResolve::NeedSettle
        | crate::unpack::DeferredResolve::Away,
      ) => {
        settle_items(session, site, admission, batch.take(), &mut deferred_error);
        if let Some(err) = deferred_error.take() {
          session.finish_resolving_with_error(err, site, admission);
          break;
        }
      }
      Ok(crate::unpack::DeferredResolve::Failed(err)) => {
        settle_items(session, site, admission, batch.take(), &mut deferred_error);
        let winner = deferred_error.take().unwrap_or(err);
        session.finish_resolving_with_error(winner, site, admission);
        break;
      }
      Ok(crate::unpack::DeferredResolve::Done) => break,
      Err(err) => {
        batch.release_all(admission);
        return Err(err);
      }
    }
  }
  let mut checked = Ok(true);
  while session.is_checking() {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    checked = session.check_turn_with((&*site, &*site), admission, quantum);
    if !matches!(checked, Ok(false)) {
      break;
    }
  }
  if checked == Ok(false) {
    checked = Ok(session.checked().is_some());
  }
  checked
}

/// Feeds `bytes` through the multi-shard deferred verification API, flushing after every
/// `batch_limit` unpacked objects (including `batch_limit = 1` to force cross-batch `OFS_DELTA`
/// resolution), and compares against serial `Session::input`.
fn fed_deferred(bytes: &[u8], piece: usize, batch_limit: usize, repository: &Repo) -> Answered {
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut site = DeferredSite {
    repository,
    kept: std::collections::BTreeMap::new(),
  };
  let mut admission = unbounded();
  let mut batch = crate::unpack::DeferredBatch::default();
  let mut deferred_error: Option<crate::unpack::Refusal> = None;
  let mut checked = Ok(false);
  for chunk in bytes.chunks(piece) {
    match session.input_deferred(chunk, &mut site, &mut admission, &mut batch) {
      Ok(crate::receive::DeferredInput::Ready) => {
        checked = Ok(true);
        break;
      }
      Ok(crate::receive::DeferredInput::More) if batch.len() >= batch_limit => {
        flush_deferred_batch(
          &mut session,
          &mut site,
          &mut admission,
          &mut batch,
          &mut deferred_error,
        );
      }
      Ok(crate::receive::DeferredInput::More) => {}
      Ok(crate::receive::DeferredInput::PackEnded(read)) => {
        flush_deferred_batch(
          &mut session,
          &mut site,
          &mut admission,
          &mut batch,
          &mut deferred_error,
        );
        let read = deferred_error.take().map_or(read, Err);
        checked = session.finish_deferred(read, &mut site, &mut admission);
        break;
      }
      Err(err) => {
        batch.release_all(&mut admission);
        checked = Err(err);
        break;
      }
    }
  }
  if checked == Ok(false) {
    flush_deferred_batch(
      &mut session,
      &mut site,
      &mut admission,
      &mut batch,
      &mut deferred_error,
    );
    checked = match deferred_error.take() {
      Some(err) => session.finish_deferred(Err(err), &mut site, &mut admission),
      None => session.end_into(&mut site, &mut admission),
    };
  }
  if checked == Ok(true) {
    let target = u64::try_from(batch_limit).unwrap_or(u64::MAX);
    checked = drive_deferred_resolve(&mut session, &mut site, &mut admission, &mut batch, target);
    assert!(batch.is_empty());
  }
  let mut written = Vec::new();
  let result = checked.and_then(|_| {
    let mut policy = git_policy(repository);
    session.answer_with(&mut policy, Some(&site), &mut written, &mut admission)
  });
  Answered { result, written }
}

/// Multi-shard deferred receive-pack verification oracle: across all 11 captured stock-git
/// scenarios and multiple piece + batch flush sizes (including 1-object batches forcing cross-batch
/// `OFS_DELTA` waits resolved through `resolve_turn_deferred`), deferred verification produces
/// byte-identical wire replies and `Received` state to serial `Session::input`.
#[test]
fn deferred_session_matches_serial_session_across_all_scenarios_and_batch_splits() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let serial = fed_in_pieces(scenario.request, 61, &repository);
    for (piece, batch_limit) in [(1, 1), (17, 1), (61, 2), (usize::MAX, 1), (usize::MAX, 64)] {
      let deferred = fed_deferred(scenario.request, piece, batch_limit, &repository);
      assert_eq!(
        deferred.written, serial.written,
        "{} (piece={piece}, batch_limit={batch_limit})",
        scenario.name
      );
      assert_eq!(
        deferred.result, serial.result,
        "{} (piece={piece}, batch_limit={batch_limit})",
        scenario.name
      );
    }
  }
}

fn fed_pipelined_overlap(request: &[u8], repository: &Repo) -> Answered {
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut site = DeferredSite {
    repository,
    kept: std::collections::BTreeMap::new(),
  };
  let mut admission = unbounded();
  let mut pending = crate::unpack::DeferredBatch::default();
  let mut in_flight: Vec<crate::unpack::Unverified> = Vec::new();
  let mut deferred_error: Option<crate::unpack::Refusal> = None;
  let mut checked = Ok(false);
  for chunk in request.chunks(19) {
    match session.input_deferred(chunk, &mut site, &mut admission, &mut pending) {
      Ok(crate::receive::DeferredInput::Ready) => {
        checked = Ok(true);
        break;
      }
      Ok(crate::receive::DeferredInput::More) if !pending.is_empty() => {
        let prev = core::mem::replace(&mut in_flight, pending.take());
        settle_items(
          &mut session,
          &mut site,
          &mut admission,
          prev,
          &mut deferred_error,
        );
      }
      Ok(crate::receive::DeferredInput::More) => {}
      Ok(crate::receive::DeferredInput::PackEnded(read)) => {
        settle_items(
          &mut session,
          &mut site,
          &mut admission,
          core::mem::take(&mut in_flight),
          &mut deferred_error,
        );
        settle_items(
          &mut session,
          &mut site,
          &mut admission,
          pending.take(),
          &mut deferred_error,
        );
        let read = deferred_error.take().map_or(read, Err);
        checked = session.finish_deferred(read, &mut site, &mut admission);
        break;
      }
      Err(err) => {
        for obj in core::mem::take(&mut in_flight) {
          admission.release(obj.hold);
        }
        pending.release_all(&mut admission);
        checked = Err(err);
        break;
      }
    }
  }
  if checked == Ok(false) {
    settle_items(
      &mut session,
      &mut site,
      &mut admission,
      core::mem::take(&mut in_flight),
      &mut deferred_error,
    );
    settle_items(
      &mut session,
      &mut site,
      &mut admission,
      pending.take(),
      &mut deferred_error,
    );
    checked = match deferred_error.take() {
      Some(err) => session.finish_deferred(Err(err), &mut site, &mut admission),
      None => session.end_into(&mut site, &mut admission),
    };
  }
  if checked == Ok(true) {
    checked = drive_deferred_resolve(&mut session, &mut site, &mut admission, &mut pending, 1);
  }
  let mut written = Vec::new();
  let result = checked.and_then(|_| {
    let mut policy = git_policy(repository);
    session.answer_with(&mut policy, Some(&site), &mut written, &mut admission)
  });
  Answered { result, written }
}

/// Pipelined overlap oracle: simulates `ReceivePack::input_pipelined` holding batch N in flight
/// while batch N+1 unpacks (forcing `OFS_DELTA` entries referencing batch N into `State::Waiting`
/// and then through `Session::resolve_turn_deferred`), verifying byte-identical wire replies and
/// `Received` state against serial `Session::input` on all 11 scenarios.
#[test]
fn pipelined_overlap_deferred_resolve_matches_serial_across_all_scenarios() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let serial = fed_in_pieces(scenario.request, 61, &repository);
    let overlap = fed_pipelined_overlap(scenario.request, &repository);
    assert_eq!(overlap.written, serial.written, "overlap {}", scenario.name);
    assert_eq!(overlap.result, serial.result, "overlap {}", scenario.name);
  }
}

/// A push's objects as a store holds them while a landed pack's window is let go (goal 93 item 2b): each read back
/// whole, but for the object at `missing`, which answers none with its let-go named ([`crate::away`]) until its window
/// is brought back (`back`).
struct LetGoOnce {
  /// The push's objects, in pack order.
  objects: Vec<crate::unpack::Object>,
  /// The object read through the let-go window.
  missing: usize,
  /// Whether the window was brought back.
  back: core::cell::Cell<bool>,
  /// The let-go the last read to answer none met.
  away: core::cell::Cell<Option<u64>>,
}

/// Shape: the let-go number [`LetGoOnce`]'s window was given back under.
const LET_GO: u64 = 7;

impl crate::unpack::Contents for LetGoOnce {
  fn content(
    &self,
    at: usize,
    id: &crate::object_name::ObjectId,
  ) -> Option<std::borrow::Cow<'_, [u8]>> {
    self.away.set(None);
    if at == self.missing && !self.back.get() {
      self.away.set(Some(LET_GO));
      return None;
    }
    let object = self.objects.get(at).filter(|object| object.id == *id)?;
    Some(std::borrow::Cow::Borrowed(object.content.as_slice()))
  }

  fn content_away(&self) -> Option<u64> {
    self.away.get()
  }
}

/// A clock that never moves: a quantum over it is never spent.
struct Still;

impl crate::store::learn::Clock for Still {
  fn now_ns(&mut self) -> u64 {
    0
  }
}

/// Goal 93 item 2b, B1's stop (main's order of 2026-11-26: the cause of B1's failures under load, from main's lines of
/// agents/w-git-b1-debug's runs 12, 13 and 15). Do: read the captured `create` whole into a session; check it in one turn
/// whose quantum is never spent, its commit's bytes read through a let-go window; bring the window back and check it
/// again. Expect: the first turn not done and not refused, the walk stopped for the window; the second done, the push
/// answered as held whole. Red before: the check's own turn loop took the walk again after its stop, met the same
/// let-go with nothing brought back between, and the commit was `Missing` (`missing necessary objects`).
#[test]
fn a_checks_turn_ends_at_its_walks_stop_on_a_let_go_window_and_is_whole_once_it_is_back() {
  let scenario = scenario("create");
  let repository = Repo::from_pack(scenario.before_pack);
  let whole = received(&scenario, &repository);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut read = session.input(scenario.request, &repository, &mut unbounded());
  if read == Ok(false) {
    read = session.end(&repository, &mut unbounded());
  }
  assert_eq!(read, Ok(true));
  resolved(&mut session, &repository);
  let contents = let_go_once(&scenario, crate::object_name::Kind::Commit);
  assert_eq!(
    turned_still(&mut session, (&repository, &contents)),
    Ok(false),
    "stopped, not refused"
  );
  assert!(session.is_checking(), "its checks still to make");
  contents.back.set(true);
  assert_eq!(
    turned_still(&mut session, (&repository, &contents)),
    Ok(true)
  );
  let mut written = Vec::new();
  let answered = session.answer(&mut git_policy(&repository), &mut written, &mut unbounded());
  assert_eq!(answered, Ok(Some(whole)));
}

/// `scenario`'s pushed objects in pack order, the first of `kind` read through a let-go window ([`LetGoOnce`]).
fn let_go_once(scenario: &Scenario, kind: crate::object_name::Kind) -> LetGoOnce {
  let at = scenario
    .request
    .windows(4)
    .position(|magic| magic == b"PACK")
    .unwrap();
  let pack = &scenario.request[at..];
  let objects = crate::unpack::read_whole(
    pack,
    crate::object_name::ObjectFormat::Sha1,
    &crate::unpack::NoIndex,
    &mut unbounded(),
  )
  .unwrap()
  .objects;
  let missing = objects
    .iter()
    .position(|object| object.kind == kind)
    .unwrap();
  LetGoOnce {
    objects,
    missing,
    back: core::cell::Cell::new(false),
    away: core::cell::Cell::new(None),
  }
}

/// `session`'s pack's waiting deltas resolved against `repository` (a turn of [`Session::check_turn`] while it is
/// resolving), so its checks are what its next turn makes.
fn resolved(session: &mut Session<'_, impl crate::receive::HiddenRefs>, repository: &Repo) {
  while session.is_resolving() {
    let mut clock = Still;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    assert_eq!(
      session.check_turn(repository, &mut unbounded(), quantum),
      Ok(false)
    );
  }
}

/// One turn of `session`'s checks against `repository`, its objects read from `contents`, over a quantum never spent.
fn turned_still(
  session: &mut Session<'_, impl crate::receive::HiddenRefs>,
  (repository, contents): (&Repo, &LetGoOnce),
) -> Result<bool, Refusal> {
  let mut clock = Still;
  let quantum = crate::store::hook_view::Quantum {
    clock: &mut clock,
    ns: u64::MAX,
  };
  session.check_turn_with((repository, contents), &mut unbounded(), quantum)
}

/// Site serving both object bytes (counting every `content()` call once `counting` is armed) and
/// pre-parsed [`crate::unpack::PushedMeta`] from worker verification groups.
struct MetaCountingSite<'r, R> {
  repository: &'r R,
  kept: std::collections::BTreeMap<crate::object_name::ObjectId, Vec<u8>>,
  commits: std::collections::BTreeMap<
    crate::object_name::ObjectId,
    (
      crate::object_name::ObjectId,
      Vec<crate::object_name::ObjectId>,
    ),
  >,
  tags: std::collections::BTreeMap<
    crate::object_name::ObjectId,
    (crate::object_name::ObjectId, crate::object_name::Kind),
  >,
  counting: core::cell::Cell<bool>,
  content_calls: core::cell::Cell<u64>,
}

impl<'r, R> MetaCountingSite<'r, R> {
  fn new(repository: &'r R) -> Self {
    Self {
      repository,
      kept: std::collections::BTreeMap::new(),
      commits: std::collections::BTreeMap::new(),
      tags: std::collections::BTreeMap::new(),
      counting: core::cell::Cell::new(false),
      content_calls: core::cell::Cell::new(0),
    }
  }

  fn record_settled(&mut self, settled: Vec<crate::receive::SettledObject>) {
    for item in settled {
      let id = item.placed.id;
      match item.placed.meta {
        Some(crate::store::ParsedMeta::Commit { tree, parents, .. }) => {
          self.commits.insert(id, (tree, parents.as_slice().to_vec()));
        }
        Some(crate::store::ParsedMeta::Tag {
          target,
          kind: Some(kind),
        }) => {
          self.tags.insert(id, (target, kind));
        }
        _ => {}
      }
      self.kept.insert(id, item.content);
    }
  }
}

impl<R: crate::receive::Repository> crate::receive::Repository for MetaCountingSite<'_, R> {
  fn object(&self, id: &crate::object_name::ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self.repository.object(id)
  }

  fn holds(&self, id: &crate::object_name::ObjectId) -> bool {
    self.repository.holds(id)
  }

  fn kind(&self, id: &crate::object_name::ObjectId) -> Option<crate::object_name::Kind> {
    self.repository.kind(id)
  }

  fn away(&self) -> Option<u64> {
    self.repository.away()
  }
}

impl<R: crate::receive::Repository> crate::unpack::Contents for MetaCountingSite<'_, R> {
  fn content(
    &self,
    _at: usize,
    id: &crate::object_name::ObjectId,
  ) -> Option<std::borrow::Cow<'_, [u8]>> {
    if self.counting.get() {
      self
        .content_calls
        .set(self.content_calls.get().saturating_add(1));
    }
    self
      .kept
      .get(id)
      .map(|bytes| std::borrow::Cow::Borrowed(bytes.as_slice()))
  }

  fn pushed_meta(
    &self,
    _at: usize,
    id: &crate::object_name::ObjectId,
  ) -> Option<crate::unpack::PushedMeta<'_>> {
    if let Some((tree, parents)) = self.commits.get(id) {
      return Some(crate::unpack::PushedMeta::Commit {
        tree: *tree,
        parents,
      });
    }
    if let Some((target, kind)) = self.tags.get(id) {
      return Some(crate::unpack::PushedMeta::Tag {
        target: *target,
        kind: *kind,
      });
    }
    None
  }
}

impl<R: crate::receive::Repository> crate::unpack::Keep for MetaCountingSite<'_, R> {
  fn keep(
    &mut self,
    _at: usize,
    object: crate::unpack::ObjectRef<'_>,
    hold: crate::Hold,
    admission: &mut crate::Admission,
  ) -> Result<(), crate::unpack::Refusal> {
    self.kept.insert(object.id, object.content.to_vec());
    admission.release(hold);
    Ok(())
  }

  fn release(&mut self, hold: crate::Hold, admission: &mut crate::Admission) {
    admission.release(hold);
  }
}

/// Verifies and settles `batch` as one worker group into `session` and `site`.
fn flush_group_batch<R: crate::receive::Repository>(
  session: &mut Session<'_, &super::HideRefs>,
  site: &mut MetaCountingSite<'_, R>,
  admission: &mut crate::Admission,
  batch: &mut crate::unpack::DeferredBatch,
  deferred_error: &mut Option<crate::unpack::Refusal>,
) {
  let raw = batch.take();
  if raw.is_empty() {
    return;
  }
  let group = crate::receive::verify_unpacked_group(session.format(), admission.left(), raw);
  let (settled, err) = session.settle_deferred_group(group, site.repository, admission);
  if deferred_error.is_none() {
    *deferred_error = err;
  }
  let mut to_record = Vec::with_capacity(settled.len());
  for item in settled {
    let hold = item.hold;
    to_record.push(crate::receive::SettledObject {
      placed: item.placed,
      content: item.content,
      hold: admission.hold(0).unwrap(),
    });
    admission.release(hold);
  }
  site.record_settled(to_record);
}

/// Drives deferred resolving and checking turns with `site.counting` enabled during checking.
fn finish_group_resolve_and_check<R: crate::receive::Repository>(
  session: &mut Session<'_, &super::HideRefs>,
  site: &mut MetaCountingSite<'_, R>,
  repository: &R,
  admission: &mut crate::Admission,
  batch: &mut crate::unpack::DeferredBatch,
) {
  let mut deferred_error = None;
  while session.is_resolving() {
    let mut clock = Still;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    let step = session
      .resolve_turn_deferred(site, admission, batch, (u64::MAX, quantum))
      .unwrap();
    flush_group_batch(session, site, admission, batch, &mut deferred_error);
    if let Some(err) = deferred_error.take() {
      session.finish_resolving_with_error(err, site, admission);
      break;
    }
    if step == crate::unpack::DeferredResolve::Done {
      break;
    }
  }
  site.counting.set(true);
  while session.is_checking() {
    let mut clock = Still;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    if session
      .check_turn_with((repository, site), admission, quantum)
      .unwrap()
    {
      break;
    }
  }
  site.counting.set(false);
}

/// Runs a full push request through `input_deferred` + `verify_unpacked_group` +
/// `settle_deferred_group` + `resolve_turn_deferred` + `check_turn_with`, returning the wire
/// report, `Received`, `WalkCounters`, and `Contents::content()` call count during checking.
fn run_group_deferred<R: crate::receive::Repository>(
  advertised: &crate::receive::Advertised<'_>,
  request: &[u8],
  repository: &R,
  admission: &mut crate::Admission,
  repo_for_policy: &Repo,
) -> (Answered, crate::receive::WalkCounters, u64) {
  let mut session = Session::new(advertised, &HIDDEN);
  let mut site = MetaCountingSite::new(repository);
  let mut batch = crate::unpack::DeferredBatch::default();
  let mut deferred_error = None;

  let mut checked = Ok(false);
  for piece in request.chunks(67) {
    match session.input_deferred(piece, &mut site, admission, &mut batch) {
      Ok(crate::receive::DeferredInput::More) => {
        flush_group_batch(
          &mut session,
          &mut site,
          admission,
          &mut batch,
          &mut deferred_error,
        );
      }
      Ok(crate::receive::DeferredInput::Ready) => {
        checked = Ok(true);
        break;
      }
      Ok(crate::receive::DeferredInput::PackEnded(read)) => {
        flush_group_batch(
          &mut session,
          &mut site,
          admission,
          &mut batch,
          &mut deferred_error,
        );
        let read = deferred_error.take().map_or(read, Err);
        checked = session.finish_deferred(read, &mut site, admission);
        break;
      }
      Err(err) => {
        batch.release_all(admission);
        checked = Err(err);
        break;
      }
    }
  }
  if checked == Ok(false) {
    flush_group_batch(
      &mut session,
      &mut site,
      admission,
      &mut batch,
      &mut deferred_error,
    );
    checked = match deferred_error.take() {
      Some(err) => session.finish_deferred(Err(err), &mut site, admission),
      None => session.end_into(&mut site, admission),
    };
  }
  if checked == Ok(true) {
    finish_group_resolve_and_check(&mut session, &mut site, repository, admission, &mut batch);
  }
  let counters = session.walk_counters();
  let reads = site.content_calls.get();
  let mut written = Vec::new();
  let result = checked.and_then(|_| {
    let mut policy = git_policy(repo_for_policy);
    session.answer_with(&mut policy, Some(&site), &mut written, admission)
  });
  (Answered { result, written }, counters, reads)
}

/// Wave-3 zero-reinflate oracle & non-vacuity gate: do run all 11 captured stock-git push
/// scenarios through worker-grouped deferred verification (`verify_unpacked_group` +
/// `settle_deferred_group`) with `PushedMeta` enabled and a counting `Contents` wrapper.
/// Expect: byte-identical wire replies and `Received` verdicts against serial `Session::input` on
/// all 11 scenarios, ZERO `Contents::content()` calls during connectivity checking on clean packs,
/// and non-zero `meta_judged`, `tree_targets_verified`, and `trees_skipped` counters.
#[test]
fn zero_reinflate_connectivity_matches_serial_with_zero_object_reads_across_all_scenarios() {
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let serial = fed_in_pieces(scenario.request, 61, &repository);
    let mut admission = unbounded();
    let (accel, counters, content_reads) = run_group_deferred(
      &ADVERTISED,
      scenario.request,
      &repository,
      &mut admission,
      &repository,
    );
    assert_eq!(accel.written, serial.written, "accel {}", scenario.name);
    assert_eq!(accel.result, serial.result, "accel {}", scenario.name);
    if matches!(
      scenario.name,
      "create" | "update" | "non-ff" | "atomic" | "hidden"
    ) {
      assert_eq!(
        content_reads, 0,
        "{}: zero commits/tags/trees may be re-inflated during checking",
        scenario.name
      );
      assert!(
        counters.meta_judged > 0,
        "{}: non-vacuity meta_judged must advance",
        scenario.name
      );
      assert!(
        counters.tree_targets_verified > 0,
        "{}: non-vacuity tree_targets_verified must advance",
        scenario.name
      );
      assert!(
        counters.trees_skipped > 0,
        "{}: non-vacuity trees_skipped must advance",
        scenario.name
      );
    }
  }
}

/// Builds a push request wire buffer with `commands`, optional `shallow` lines, and a whole-object
/// pack carrying `objects`.
fn build_push_request(
  format: crate::object_name::ObjectFormat,
  shallow: &[crate::object_name::ObjectId],
  commands: &[(
    crate::object_name::ObjectId,
    crate::object_name::ObjectId,
    &[u8],
  )],
  objects: &[(crate::object_name::Kind, &[u8])],
) -> Vec<u8> {
  use crate::pktline;

  let mut out = Vec::new();
  for id in shallow {
    let line = format!("shallow {id}\n");
    pktline::write(pktline::Packet::Data(line.as_bytes()), &mut out).unwrap();
  }
  for (idx, (old, new, name)) in commands.iter().enumerate() {
    let mut line = format!("{old} {new} ").into_bytes();
    line.extend_from_slice(name);
    if idx == 0 {
      line.push(0);
      line.extend_from_slice(b"report-status");
      if format == crate::object_name::ObjectFormat::Sha256 {
        line.extend_from_slice(b" object-format=sha256");
      }
    }
    line.push(b'\n');
    pktline::write(pktline::Packet::Data(&line), &mut out).unwrap();
  }
  pktline::write(pktline::Packet::Flush, &mut out).unwrap();
  let pack = crate::pack::of_whole(format, objects.iter().copied()).unwrap();
  out.extend_from_slice(&pack);
  out
}

/// Builds raw git tree bytes from `(mode, name, id)` entries.
fn make_tree(entries: &[(&[u8], &[u8], crate::object_name::ObjectId)]) -> Vec<u8> {
  let mut out = Vec::new();
  for (mode, name, id) in entries {
    out.extend_from_slice(mode);
    out.push(b' ');
    out.extend_from_slice(name);
    out.push(0);
    out.extend_from_slice(id.as_bytes());
  }
  out
}

/// Builds raw valid git commit bytes.
fn make_commit(
  tree: crate::object_name::ObjectId,
  parents: &[crate::object_name::ObjectId],
  msg: &str,
) -> Vec<u8> {
  let mut s = format!("tree {tree}\n");
  for parent in parents {
    s.push_str(&format!("parent {parent}\n"));
  }
  s.push_str("author Test <t@example.com> 1700000000 +0000\n");
  s.push_str("committer Test <t@example.com> 1700000000 +0000\n\n");
  s.push_str(msg);
  s.into_bytes()
}

/// Builds raw valid git annotated tag bytes.
fn make_tag(target: crate::object_name::ObjectId, target_type: &str, name: &str) -> Vec<u8> {
  format!(
    "object {target}\ntype {target_type}\ntag {name}\ntagger Test <t@example.com> 1700000000 +0000\n\nmsg\n"
  )
  .into_bytes()
}

/// Wrapper repository that simulates one let-go window on `repository.kind(&away_id)` until
/// `back` is flipped to `true`, testing `Pass::TreeTargets` away-window pause & resume.
struct RepoAwayOnce<'r> {
  inner: &'r Repo,
  away_id: crate::object_name::ObjectId,
  back: core::cell::Cell<bool>,
  last_away: core::cell::Cell<Option<u64>>,
}

impl crate::receive::Repository for RepoAwayOnce<'_> {
  fn object(&self, id: &crate::object_name::ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self.last_away.set(None);
    if *id == self.away_id && !self.back.get() {
      self.last_away.set(Some(LET_GO));
      return None;
    }
    self.inner.object(id)
  }

  fn holds(&self, id: &crate::object_name::ObjectId) -> bool {
    self.inner.holds(id)
  }

  fn kind(&self, id: &crate::object_name::ObjectId) -> Option<crate::object_name::Kind> {
    self.last_away.set(None);
    if *id == self.away_id && !self.back.get() {
      self.last_away.set(Some(LET_GO));
      return None;
    }
    self.inner.kind(id)
  }

  fn away(&self) -> Option<u64> {
    self.last_away.get()
  }
}

/// Runs a serial `Session::input` push to completion for oracle comparison.
fn run_serial_for_advertised(
  advertised: &crate::receive::Advertised<'_>,
  request: &[u8],
  repo: &Repo,
) -> Answered {
  let mut serial_sess = Session::new(advertised, &HIDDEN);
  assert_eq!(serial_sess.input(request, repo, &mut unbounded()), Ok(true));
  while serial_sess.is_checking() {
    let mut clock = Still;
    serial_sess
      .check_turn(
        repo,
        &mut unbounded(),
        crate::store::hook_view::Quantum {
          clock: &mut clock,
          ns: u64::MAX,
        },
      )
      .unwrap();
  }
  let mut written = Vec::new();
  let result = serial_sess.answer(&mut git_policy(repo), &mut written, &mut unbounded());
  Answered { result, written }
}

/// Verifies complete, partial-missing, wrong-kind, and shallow pushes for `format`.
fn assert_zero_reinflate_cases_for_format(format: crate::object_name::ObjectFormat) {
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};

  let zero = ObjectId::null(format);
  let advertised = crate::receive::Advertised {
    format,
    ..ADVERTISED
  };
  let blob = b"hello world\n".to_vec();
  let blob_id = name_of(format, Kind::Blob, &blob).unwrap();
  let absent_submodule = name_of(format, Kind::Commit, b"absent submodule commit").unwrap();
  let empty_tree: Vec<u8> = Vec::new();
  let empty_tree_id = name_of(format, Kind::Tree, &empty_tree).unwrap();
  let tree = make_tree(&[
    (b"100644", b"a.txt", blob_id),
    (b"40000", b"empty", empty_tree_id),
    (b"160000", b"sub", absent_submodule),
  ]);
  let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
  let commit = make_commit(tree_id, &[], "root\n");
  let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
  let tag = make_tag(commit_id, "commit", "v1");
  let tag_id = name_of(format, Kind::Tag, &tag).unwrap();
  let empty_pack = crate::pack::of_whole(ObjectFormat::Sha1, core::iter::empty()).unwrap();
  let repo = Repo::from_pack(&empty_pack);

  // 1. Complete push with commit + tree + empty tree + gitlink + annotated tag: 0 reads.
  let req = build_push_request(
    format,
    &[],
    &[
      (zero, commit_id, b"refs/heads/main"),
      (zero, tag_id, b"refs/tags/v1"),
    ],
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &empty_tree),
      (Kind::Tree, &tree),
      (Kind::Commit, &commit),
      (Kind::Tag, &tag),
    ],
  );
  let (accel, counters, reads) =
    run_group_deferred(&advertised, &req, &repo, &mut unbounded(), &repo);
  assert_eq!(reads, 0, "{format:?}: complete push must read 0 bytes");
  assert_eq!(counters.meta_judged, 2);
  assert_eq!(counters.trees_skipped, 2);
  assert!(counters.tree_targets_verified >= 2);
  assert!(
    accel
      .result
      .unwrap()
      .unwrap()
      .outcomes
      .iter()
      .all(|o| matches!(o, crate::receive::Outcome::Ok(_)))
  );

  // 2. Multi-command partial push: cmd 1 Complete, cmd 2 reaches tree missing a blob.
  let missing_blob_id = name_of(format, Kind::Blob, b"missing blob").unwrap();
  let bad_tree = make_tree(&[(b"100644", b"gone.txt", missing_blob_id)]);
  let bad_commit = make_commit(
    name_of(format, Kind::Tree, &bad_tree).unwrap(),
    &[],
    "bad\n",
  );
  let bad_commit_id = name_of(format, Kind::Commit, &bad_commit).unwrap();
  let partial_req = build_push_request(
    format,
    &[],
    &[
      (zero, commit_id, b"refs/heads/good"),
      (zero, bad_commit_id, b"refs/heads/bad"),
    ],
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &empty_tree),
      (Kind::Tree, &tree),
      (Kind::Commit, &commit),
      (Kind::Tree, &bad_tree),
      (Kind::Commit, &bad_commit),
    ],
  );
  let serial = run_serial_for_advertised(&advertised, &partial_req, &repo);
  let (accel_partial, partial_counters, _) =
    run_group_deferred(&advertised, &partial_req, &repo, &mut unbounded(), &repo);
  assert_eq!(accel_partial.written, serial.written);
  assert_eq!(accel_partial.result, serial.result);
  assert_eq!(partial_counters.trees_skipped, 0);

  // 3. Wrong-kind tree entry + wrong-kind tag + shallow commit missing parent.
  assert_wrong_kind_and_shallow(
    &advertised,
    &repo,
    (&blob, &empty_tree, &tree, &commit),
    (empty_tree_id, commit_id),
  );
}

/// Verifies wrong-kind tree/tag targets and shallow missing parents for `advertised.format`.
fn assert_wrong_kind_and_shallow(
  advertised: &crate::receive::Advertised<'_>,
  repo: &Repo,
  (blob, empty_tree, tree, commit): (&[u8], &[u8], &[u8], &[u8]),
  (empty_tree_id, commit_id): (crate::object_name::ObjectId, crate::object_name::ObjectId),
) {
  use crate::object_name::{Kind, ObjectId, name_of};

  let format = advertised.format;
  let zero = ObjectId::null(format);
  let wrong_tree = make_tree(&[(b"100644", b"dir_as_file", empty_tree_id)]);
  let wrong_commit = make_commit(
    name_of(format, Kind::Tree, &wrong_tree).unwrap(),
    &[],
    "wrong\n",
  );
  let wrong_commit_id = name_of(format, Kind::Commit, &wrong_commit).unwrap();
  let wrong_tag = make_tag(commit_id, "blob", "badtag");
  let wrong_tag_id = name_of(format, Kind::Tag, &wrong_tag).unwrap();
  let wrong_req = build_push_request(
    format,
    &[],
    &[
      (zero, wrong_commit_id, b"refs/heads/wrong"),
      (zero, wrong_tag_id, b"refs/tags/badtag"),
    ],
    &[
      (Kind::Blob, blob),
      (Kind::Tree, empty_tree),
      (Kind::Tree, tree),
      (Kind::Commit, commit),
      (Kind::Tree, &wrong_tree),
      (Kind::Commit, &wrong_commit),
      (Kind::Tag, &wrong_tag),
    ],
  );
  let (accel_wrong, _, _) =
    run_group_deferred(advertised, &wrong_req, repo, &mut unbounded(), repo);
  assert!(
    accel_wrong
      .result
      .unwrap()
      .unwrap()
      .outcomes
      .iter()
      .all(|o| !matches!(o, crate::receive::Outcome::Ok(_)))
  );

  let missing_parent = name_of(format, Kind::Commit, b"missing parent").unwrap();
  let shallow_commit = make_commit(empty_tree_id, &[missing_parent], "shallow\n");
  let shallow_id = name_of(format, Kind::Commit, &shallow_commit).unwrap();
  let shallow_req = build_push_request(
    format,
    &[shallow_id],
    &[(zero, shallow_id, b"refs/heads/shallow")],
    &[(Kind::Tree, empty_tree), (Kind::Commit, &shallow_commit)],
  );
  let (accel_shallow, _, _) =
    run_group_deferred(advertised, &shallow_req, repo, &mut unbounded(), repo);
  assert!(String::from_utf8_lossy(&accel_shallow.written).contains("shallow update not allowed"));
}

/// Verifies `repository.away()` pause/resume inside `Pass::TreeTargets` and `TreeEdgeSet`
/// admission-overflow fallback.
fn assert_tree_targets_away_and_overflow() {
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};

  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let repo_blob = b"existing repo blob\n".to_vec();
  let repo_blob_id = name_of(format, Kind::Blob, &repo_blob).unwrap();
  let seed_pack =
    crate::pack::of_whole(format, [(Kind::Blob, repo_blob.as_slice())].into_iter()).unwrap();
  let repo = Repo::from_pack(&seed_pack);
  let thin_tree = make_tree(&[(b"100644", b"from_repo.txt", repo_blob_id)]);
  let thin_commit = make_commit(
    name_of(format, Kind::Tree, &thin_tree).unwrap(),
    &[],
    "thin\n",
  );
  let thin_commit_id = name_of(format, Kind::Commit, &thin_commit).unwrap();
  let thin_req = build_push_request(
    format,
    &[],
    &[(zero, thin_commit_id, b"refs/heads/thin")],
    &[(Kind::Tree, &thin_tree), (Kind::Commit, &thin_commit)],
  );
  let away_repo = RepoAwayOnce {
    inner: &repo,
    away_id: repo_blob_id,
    back: core::cell::Cell::new(false),
    last_away: core::cell::Cell::new(None),
  };
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut site = MetaCountingSite::new(&away_repo);
  let mut batch = crate::unpack::DeferredBatch::default();
  let mut admission = unbounded();
  let crate::receive::DeferredInput::PackEnded(read) = session
    .input_deferred(&thin_req, &mut site, &mut admission, &mut batch)
    .unwrap()
  else {
    panic!("expected PackEnded");
  };
  let mut deferred_error = None;
  flush_group_batch(
    &mut session,
    &mut site,
    &mut admission,
    &mut batch,
    &mut deferred_error,
  );
  assert!(deferred_error.is_none());
  assert_eq!(
    session.finish_deferred(read, &mut site, &mut admission),
    Ok(true)
  );
  while session.is_resolving() {
    let mut clock = Still;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    session
      .resolve_turn_deferred(&mut site, &mut admission, &mut batch, (u64::MAX, quantum))
      .unwrap();
  }
  site.counting.set(true);
  let mut clock = Still;
  let quantum = crate::store::hook_view::Quantum {
    clock: &mut clock,
    ns: u64::MAX,
  };
  assert_eq!(
    session.check_turn_with((&away_repo, &site), &mut admission, quantum),
    Ok(false)
  );
  away_repo.back.set(true);
  let quantum = crate::store::hook_view::Quantum {
    clock: &mut clock,
    ns: u64::MAX,
  };
  assert_eq!(
    session.check_turn_with((&away_repo, &site), &mut admission, quantum),
    Ok(true)
  );
  assert_eq!(site.content_calls.get(), 0);
  assert_eq!(session.walk_counters().trees_skipped, 1);
  assert_eq!(session.walk_counters().tree_targets_verified, 1);
  assert_tree_edges_overflow_fallback(&thin_req, &repo);
}

/// Verifies `TreeEdgeSet` releases all holds and falls back cleanly under tight admission.
fn assert_tree_edges_overflow_fallback(thin_req: &[u8], repo: &Repo) {
  let mut tight = crate::Admission::new(4096);
  let (tight_res, tight_counters, _) =
    run_group_deferred(&ADVERTISED, thin_req, repo, &mut tight, repo);
  assert!(
    tight_res
      .result
      .unwrap()
      .unwrap()
      .outcomes
      .iter()
      .all(|o| matches!(o, crate::receive::Outcome::Ok(_)))
  );
  assert_eq!(tight_counters.trees_skipped, 0);
}

/// Wave-3 edge-case oracle: verifies zero-reinflate connectivity matches naive `Session::input`
/// across submodules/gitlinks, annotated tags (valid and wrong-kind), multi-command partial
/// missing-blob fallback, wrong-kind tree entries, shallow commits, SHA-256 repos, `TreeEdgeSet`
/// admission-overflow fallback, and `repository.away()` pause/resume inside `Pass::TreeTargets`.
#[test]
fn zero_reinflate_connectivity_handles_submodules_tags_partial_missing_shallow_away_and_overflow() {
  for format in [
    crate::object_name::ObjectFormat::Sha1,
    crate::object_name::ObjectFormat::Sha256,
  ] {
    assert_zero_reinflate_cases_for_format(format);
  }
  assert_tree_targets_away_and_overflow();
}

/// Feeds `request` in pipelined overlap mode so `OFS_DELTA`/`REF_DELTA` entries enter `Waiting`.
fn feed_overlap_for_double_buf(
  session: &mut Session<'static, &'static super::HideRefs>,
  site: &mut DeferredSite<'_>,
  admission: &mut crate::Admission,
  request: &[u8],
) -> Result<bool, crate::receive::Refusal> {
  let mut pending = crate::unpack::DeferredBatch::default();
  let mut in_flight: Vec<crate::unpack::Unverified> = Vec::new();
  let mut deferred_error: Option<crate::unpack::Refusal> = None;
  let mut checked = Ok(false);
  for piece in request.chunks(37) {
    match session.input_deferred(piece, site, admission, &mut pending) {
      Ok(crate::receive::DeferredInput::More) => {
        if !pending.is_empty() {
          settle_items(
            session,
            site,
            admission,
            core::mem::take(&mut in_flight),
            &mut deferred_error,
          );
          in_flight = pending.take();
        }
      }
      Ok(crate::receive::DeferredInput::Ready) => return Ok(true),
      Ok(crate::receive::DeferredInput::PackEnded(read)) => {
        settle_items(
          session,
          site,
          admission,
          core::mem::take(&mut in_flight),
          &mut deferred_error,
        );
        settle_items(
          session,
          site,
          admission,
          pending.take(),
          &mut deferred_error,
        );
        let read = deferred_error.take().map_or(read, Err);
        return session.finish_deferred(read, site, admission);
      }
      Err(err) => {
        for obj in core::mem::take(&mut in_flight) {
          admission.release(obj.hold);
        }
        pending.release_all(admission);
        return Err(err);
      }
    }
  }
  if checked == Ok(false) {
    settle_items(
      session,
      site,
      admission,
      core::mem::take(&mut in_flight),
      &mut deferred_error,
    );
    settle_items(
      session,
      site,
      admission,
      pending.take(),
      &mut deferred_error,
    );
    checked = match deferred_error.take() {
      Some(err) => session.finish_deferred(Err(err), site, admission),
      None => session.end_into(site, admission),
    };
  }
  checked
}

/// Drives double-buffered `resolve_turn_deferred` mirroring `ReceivePack::resolve_step_pipelined`.
fn drive_double_buffered_resolve(
  session: &mut Session<'static, &'static super::HideRefs>,
  site: &mut DeferredSite<'_>,
  admission: &mut crate::Admission,
) -> u64 {
  let mut pending = crate::unpack::DeferredBatch::default();
  let mut in_flight: Vec<crate::unpack::Unverified> = Vec::new();
  let mut deferred_error: Option<crate::unpack::Refusal> = None;
  let mut clock = super::Ticking(0);
  let mut need_settles = 0u64;
  while session.is_resolving() {
    let had_in_flight = !in_flight.is_empty();
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    let outcome = session
      .resolve_turn_deferred(site, admission, &mut pending, (1, quantum))
      .unwrap();
    settle_items(
      session,
      site,
      admission,
      core::mem::take(&mut in_flight),
      &mut deferred_error,
    );
    if let Some(err) = deferred_error.take() {
      pending.release_all(admission);
      session.finish_resolving_with_error(err, site, admission);
      break;
    }
    match outcome {
      crate::unpack::DeferredResolve::Failed(err) => {
        pending.release_all(admission);
        session.finish_resolving_with_error(err, site, admission);
        break;
      }
      crate::unpack::DeferredResolve::Done => {
        settle_items(
          session,
          site,
          admission,
          pending.take(),
          &mut deferred_error,
        );
        if let Some(err) = deferred_error.take() {
          session.finish_resolving_with_error(err, site, admission);
        }
        break;
      }
      crate::unpack::DeferredResolve::Away => {
        settle_items(
          session,
          site,
          admission,
          pending.take(),
          &mut deferred_error,
        );
      }
      crate::unpack::DeferredResolve::NeedSettle => {
        need_settles = need_settles.saturating_add(1);
        if had_in_flight && !pending.is_empty() {
          in_flight = pending.take();
        } else {
          settle_items(
            session,
            site,
            admission,
            pending.take(),
            &mut deferred_error,
          );
        }
      }
      crate::unpack::DeferredResolve::Batch => {
        if !pending.is_empty() {
          in_flight = pending.take();
        }
      }
    }
  }
  while session.is_checking() {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    if session
      .check_turn_with((&*site, &*site), admission, quantum)
      .unwrap()
    {
      break;
    }
  }
  need_settles
}

/// Wave-3 double-buffered `resolve_step_pipelined` oracle: simulates holding Batch N in flight
/// while Batch N+1 resolves waiting deltas (`resolve_turn_deferred` with `target = 1`), exercising
/// `DeferredResolve::Batch`, `DeferredResolve::NeedSettle`, thin outside bases, and exact
/// pack-order error precedence (`deferred_error` in `in_flight` vs `DeferredResolve::Failed`).
#[test]
fn double_buffered_deferred_resolve_matches_serial_and_preserves_pack_order_errors() {
  let mut total_need_settle = 0u64;
  for scenario in scenarios() {
    let repository = Repo::from_pack(scenario.before_pack);
    let serial = fed_in_pieces(scenario.request, 61, &repository);
    let mut admission = unbounded();
    let mut session = Session::new(&ADVERTISED, &HIDDEN);
    let mut site = DeferredSite {
      repository: &repository,
      kept: std::collections::BTreeMap::new(),
    };
    let checked =
      feed_overlap_for_double_buf(&mut session, &mut site, &mut admission, scenario.request);
    if checked == Ok(true) {
      total_need_settle = total_need_settle.saturating_add(drive_double_buffered_resolve(
        &mut session,
        &mut site,
        &mut admission,
      ));
    }
    let mut written = Vec::new();
    let result = checked.and_then(|_| {
      let mut policy = git_policy(&repository);
      session.answer_with(&mut policy, Some(&site), &mut written, &mut admission)
    });
    assert_eq!(written, serial.written, "double-buf {}", scenario.name);
    assert_eq!(result, serial.result, "double-buf {}", scenario.name);
  }
  assert!(
    total_need_settle > 0,
    "non-vacuity: double-buffered resolve must hit NeedSettle"
  );
}

/// Feeds `request` in 67-byte pieces through group-deferred intake and finishes the pack read.
fn feed_group_deferred_request(
  session: &mut Session<'static, &'static super::HideRefs>,
  site: &mut MetaCountingSite<'_, Repo>,
  admission: &mut crate::Admission,
  batch: &mut crate::unpack::DeferredBatch,
  request: &[u8],
) -> Option<crate::unpack::Refusal> {
  let mut deferred_error = None;
  for piece in request.chunks(67) {
    match session
      .input_deferred(piece, site, admission, batch)
      .unwrap()
    {
      crate::receive::DeferredInput::More => {
        flush_group_batch(session, site, admission, batch, &mut deferred_error);
      }
      crate::receive::DeferredInput::PackEnded(read) => {
        flush_group_batch(session, site, admission, batch, &mut deferred_error);
        let read = deferred_error.take().map_or(read, Err);
        assert!(session.finish_deferred(read, site, admission).unwrap());
        break;
      }
      crate::receive::DeferredInput::Ready => break,
    }
  }
  deferred_error
}

/// Drains `Session::resolve_turn_deferred` with `flush_group_batch` until resolving finishes.
fn drain_group_deferred_resolve(
  session: &mut Session<'static, &'static super::HideRefs>,
  site: &mut MetaCountingSite<'_, Repo>,
  admission: &mut crate::Admission,
  batch: &mut crate::unpack::DeferredBatch,
  deferred_error: &mut Option<crate::unpack::Refusal>,
) {
  let mut clock = Still;
  while session.is_resolving() {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    let step = session
      .resolve_turn_deferred(site, admission, batch, (u64::MAX, quantum))
      .unwrap();
    flush_group_batch(session, site, admission, batch, deferred_error);
    if step == crate::unpack::DeferredResolve::Done {
      break;
    }
  }
}

/// Steps `check_turn_with` one unit at a time (`ns = 0`) and reports whether `TreeEdgeSet` dropped
/// its hash table while verifying and then dropped all retained bytes before `Checking` completed.
fn step_checking_tracking_tree_edge_drops(
  session: &mut Session<'static, &'static super::HideRefs>,
  repository: &Repo,
  site: &MetaCountingSite<'_, Repo>,
  admission: &mut crate::Admission,
) -> (bool, bool) {
  let mut clock = Still;
  let mut saw_table_dropped_while_verifying = false;
  let mut saw_empty_before_checked = false;
  while session.is_checking() {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    let done = session
      .check_turn_with((repository, site), admission, quantum)
      .unwrap();
    let (total, table) = session.tree_edges_retained_bytes();
    saw_table_dropped_while_verifying |= total > 0 && table == 0;
    saw_empty_before_checked |= !done && total == 0 && table == 0;
    if done {
      break;
    }
  }
  (saw_table_dropped_while_verifying, saw_empty_before_checked)
}

/// Asserts non-vacuity zero-reinflate walk counters and byte-identical reply against `serial`.
fn assert_zero_reinflate_counters_and_reply(
  session: &mut Session<'static, &'static super::HideRefs>,
  repository: &Repo,
  site: &MetaCountingSite<'_, Repo>,
  admission: &mut crate::Admission,
  serial: &Answered,
) {
  let counters = session.walk_counters();
  assert!(counters.meta_judged > 0);
  assert!(counters.tree_targets_verified > 0);
  assert!(counters.trees_skipped > 0);
  assert_eq!(site.content_calls.get(), 0);

  let mut written = Vec::new();
  let mut policy = git_policy(repository);
  let received = session
    .answer_with(&mut policy, Some(site), &mut written, admission)
    .unwrap();
  assert_eq!(written, serial.written);
  assert_eq!(Ok(received), serial.result);
}

/// Wave-3 RSS eager-drop gate: do drive a deferred multi-tree push (`create`) through
/// `input_deferred` + `verify_unpacked_group` + `settle_deferred_group`, then step
/// `check_turn_with` one unit at a time (`ns = 0`).
/// Expect:
/// 1. `tree_edges_retained_bytes()` holds non-zero `(total, table)` while trees accumulate,
/// 2. `table_bytes` drops to `0` while `total_bytes > 0` upon entering `Pass::TreeTargets`,
/// 3. `(total_bytes, table_bytes) == (0, 0)` once `Pass::TreeTargets` finishes (and entering
///    `State::Checked` / `Sealing`),
/// 4. zero object re-inflations (`content_calls == 0`) and byte-identical reply to serial intake.
#[test]
fn tree_edge_set_drops_hash_table_before_verify_and_holds_zero_bytes_into_sealing() {
  let scenario = scenarios()
    .into_iter()
    .find(|s| s.name == "create")
    .expect("create scenario");
  let repository = Repo::from_pack(scenario.before_pack);
  let serial = fed_in_pieces(scenario.request, 61, &repository);
  let mut admission = unbounded();
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut site = MetaCountingSite::new(&repository);
  let mut batch = crate::unpack::DeferredBatch::default();

  let mut deferred_error = feed_group_deferred_request(
    &mut session,
    &mut site,
    &mut admission,
    &mut batch,
    scenario.request,
  );
  drain_group_deferred_resolve(
    &mut session,
    &mut site,
    &mut admission,
    &mut batch,
    &mut deferred_error,
  );
  let (before_total, before_table) = session.tree_edges_retained_bytes();
  assert!(
    before_total > 0 && before_table > 0,
    "non-vacuity: TreeEdgeSet must hold targets and dedup table before checking: ({before_total}, {before_table})"
  );

  site.counting.set(true);
  let (saw_table_dropped_while_verifying, saw_empty_before_checked) =
    step_checking_tracking_tree_edge_drops(&mut session, &repository, &site, &mut admission);
  site.counting.set(false);

  assert!(
    saw_table_dropped_while_verifying,
    "TreeEdgeSet hash table must drop to 0 while verifying Pass::TreeTargets"
  );
  assert!(
    saw_empty_before_checked,
    "TreeEdgeSet must drop completely to (0, 0) before Pass::States completes"
  );
  assert_eq!(
    session.tree_edges_retained_bytes(),
    (0, 0),
    "zero TreeEdgeSet bytes may be retained entering Checked/Sealing"
  );
  assert_zero_reinflate_counters_and_reply(
    &mut session,
    &repository,
    &site,
    &mut admission,
    &serial,
  );
}

/// Wave-3 RSS error-path eager-drop & fsck parity gate: do drive a deferred pack containing valid
/// trees followed by an invalid-fsck commit (malformed author line) through
/// `verify_unpacked_group` + `settle_deferred_group` + `check_turn_with`.
///
/// Expect: byte-identical refusal to serial `Session::input` AND `tree_edges_retained_bytes() == (0, 0)`
/// after the fsck refusal (no retained edge set on rejected packs).
#[test]
fn tree_edge_set_releases_all_bytes_on_fsck_refusal_matching_serial() {
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  let blob = b"hello world\n";
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, blob).unwrap();
  let mut tree = Vec::new();
  tree.extend_from_slice(b"100644 hello.txt\0");
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let bad_commit =
    format!("tree {tree_id}\nauthor malformed-no-email 1 +0000\n\nbad\n").into_bytes();
  let bad_id = name_of(ObjectFormat::Sha1, Kind::Commit, &bad_commit).unwrap();

  let pack = crate::pack::of_whole(
    ObjectFormat::Sha1,
    [
      (Kind::Blob, blob.as_slice()),
      (Kind::Tree, tree.as_slice()),
      (Kind::Commit, bad_commit.as_slice()),
    ]
    .into_iter(),
  )
  .unwrap();
  let zero = ObjectId::null(ObjectFormat::Sha1);
  let line = format!("{zero} {bad_id} refs/heads/main\0report-status\n");
  let mut request = Vec::new();
  crate::pktline::write(crate::pktline::Packet::Data(line.as_bytes()), &mut request).unwrap();
  crate::pktline::write(crate::pktline::Packet::Flush, &mut request).unwrap();
  request.extend_from_slice(&pack);

  let repository = Repo::default();
  let serial = fed_in_pieces(&request, 61, &repository);
  let mut admission = unbounded();
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut site = MetaCountingSite::new(&repository);
  let mut batch = crate::unpack::DeferredBatch::default();
  let _ = feed_group_deferred_request(
    &mut session,
    &mut site,
    &mut admission,
    &mut batch,
    &request,
  );
  finish_group_resolve_and_check(
    &mut session,
    &mut site,
    &repository,
    &mut admission,
    &mut batch,
  );
  assert_eq!(
    session.tree_edges_retained_bytes(),
    (0, 0),
    "TreeEdgeSet must release all bytes on fsck refusal"
  );
  let mut written = Vec::new();
  let mut policy = git_policy(&repository);
  let received = session
    .answer_with(&mut policy, Some(&site), &mut written, &mut admission)
    .unwrap();
  assert_eq!(written, serial.written);
  assert_eq!(Ok(received), serial.result);
}

/// Builds a two-entry pack (`at = 0`: whole blob, `at = 1`: `OFS_DELTA` based on `at = 0`)
/// wrapped in a `receive-pack` request, returning `(request, base_offset, child_offset)`.
fn ofs_delta_pair_request() -> (Vec<u8>, u64, u64) {
  use crate::out::Out as _;
  use flate2::Compression;
  use flate2::write::ZlibEncoder;
  use std::io::Write;

  let base = b"shared prefix for settle_named refusal test in session\n";
  let suffix = b"delta tail\n";
  let prefix_len = 24usize;
  let mut delta = Vec::new();
  crate::delta::write_sizes(
    crate::delta::Sizes {
      source: crate::to_u64(base.len()),
      target: crate::to_u64(prefix_len + suffix.len()),
    },
    &mut delta,
  );
  crate::delta::write_copy(0, crate::to_u64(prefix_len), &mut delta).unwrap();
  crate::delta::write_insert(suffix, &mut delta);

  let deflate = |raw: &[u8]| -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
  };

  let mut pack = Vec::new();
  let mut writer = crate::pack::Writer::new(crate::object_name::ObjectFormat::Sha1, 2, &mut pack);
  let mut written = 12u64;
  let base_offset = written;
  let mut hdr = Vec::new();
  crate::entry::write(
    crate::entry::Header {
      representation: crate::entry::Representation::Whole(crate::object_name::Kind::Blob),
      size: crate::to_u64(base.len()),
    },
    base_offset,
    &mut hdr,
  )
  .unwrap();
  let body = deflate(base);
  writer.put(&hdr);
  writer.put(&body);
  written = written + crate::to_u64(hdr.len()) + crate::to_u64(body.len());

  let child_offset = written;
  hdr.clear();
  crate::entry::write(
    crate::entry::Header {
      representation: crate::entry::Representation::OfsDelta { base: base_offset },
      size: crate::to_u64(delta.len()),
    },
    child_offset,
    &mut hdr,
  )
  .unwrap();
  let body = deflate(&delta);
  writer.put(&hdr);
  writer.put(&body);
  writer.finish().unwrap();

  let mut child_bytes = base[..prefix_len].to_vec();
  child_bytes.extend_from_slice(suffix);
  let child_id = crate::object_name::name_of(
    crate::object_name::ObjectFormat::Sha1,
    crate::object_name::Kind::Blob,
    &child_bytes,
  )
  .unwrap();
  let zero = crate::object_name::ObjectId::null(crate::object_name::ObjectFormat::Sha1);
  let line = format!("{zero} {child_id} refs/heads/main\0report-status\n");
  let mut request = Vec::new();
  crate::pktline::write(crate::pktline::Packet::Data(line.as_bytes()), &mut request).unwrap();
  crate::pktline::write(crate::pktline::Packet::Flush, &mut request).unwrap();
  request.extend_from_slice(&pack);
  (request, base_offset, child_offset)
}

/// R1 `[P4]` (`no-hidden-flow-control`): Do: feed a two-entry pack (`at = 0` whole blob, `at = 1`
/// `OFS_DELTA` child) through `Session::input_deferred` and try to settle the child before its
/// base, settle an already-settled entry twice, and settle an out-of-range entry index.
/// Expect: `settle_deferred_group` / `settle_deferred` returns a typed
/// `unpack::Refusal::UnsettledEntry` instead of silently turning `None` into a whole object, emits
/// zero bogus `SettledObject`s, releases every admission hold, and `finish_deferred` refuses the
/// push cleanly without looping in `NeedSettle`.
#[test]
fn settle_named_failure_returns_typed_refusal_and_stops_push_cleanly() {
  let (request, base_offset, child_offset) = ofs_delta_pair_request();
  let repository = Repo::default();
  let refusal =
    assert_out_of_order_settle_refused(&request, (base_offset, child_offset), &repository);
  assert_eq!(
    refusal,
    crate::unpack::Refusal::UnsettledEntry { at: child_offset }
  );
  assert_duplicate_and_out_of_range_settle_refused(&request, base_offset, &repository);
}

/// Feeds `request` through deferred intake into a fresh `Session` and returns
/// `(admission, session, site, group, before_holds, held_bytes)`.
fn deferred_pair_session<'r>(
  request: &[u8],
  repository: &'r Repo,
) -> (
  crate::Admission,
  Session<'static, &'static super::HideRefs>,
  MetaCountingSite<'r, Repo>,
  crate::receive::VerifiedGroup,
  u64,
  u64,
) {
  let mut admission = crate::Admission::new(1 << 20);
  let mut session = Session::new(&ADVERTISED, &HIDDEN);
  let mut site = MetaCountingSite::new(repository);
  let mut batch = crate::unpack::DeferredBatch::default();
  let outcome = session
    .input_deferred(request, &mut site, &mut admission, &mut batch)
    .unwrap();
  assert_eq!(outcome, super::super::DeferredInput::PackEnded(Ok(())));
  let before_holds = admission.left();
  let group = crate::receive::verify_unpacked_group(session.format(), u64::MAX, batch.take());
  let held_bytes: u64 = group.items.iter().map(|item| item.hold.bytes()).sum();
  (admission, session, site, group, before_holds, held_bytes)
}

/// Asserts settling an `OFS_DELTA` child before its in-pack base returns
/// `Refusal::UnsettledEntry { at: child_offset }`, emits zero settled objects, releases all holds,
/// and finishes cleanly with that refusal instead of looping in `NeedSettle`.
fn assert_out_of_order_settle_refused(
  request: &[u8],
  (base_offset, child_offset): (u64, u64),
  repository: &Repo,
) -> crate::unpack::Refusal {
  let (mut admission, mut session, mut site, mut group, before_holds, held_bytes) =
    deferred_pair_session(request, repository);
  assert_eq!(
    (
      group.items.len(),
      group.items[0].offset,
      group.items[1].offset
    ),
    (2, base_offset, child_offset)
  );
  group.items.reverse();

  let (settled, err) = session.settle_deferred_group(group, repository, &mut admission);
  let expected = crate::unpack::Refusal::UnsettledEntry { at: child_offset };
  assert_eq!(
    (err, settled.is_empty(), admission.left()),
    (Some(expected), true, before_holds + held_bytes)
  );

  let finished = session
    .finish_deferred(Err(expected), &mut site, &mut admission)
    .unwrap();
  let mut clock = Still;
  let quantum = crate::store::hook_view::Quantum {
    clock: &mut clock,
    ns: u64::MAX,
  };
  let checked_done = session
    .check_turn_with((repository, &site), &mut admission, quantum)
    .unwrap();
  assert_eq!(
    (finished, session.is_resolving(), checked_done),
    (true, false, true)
  );
  assert!(matches!(
    session.checked().expect("checked refusal").unpacked,
    Some(Err(crate::receive::PackRefused {
      why: crate::receive::PackRefusal::Unpack(got),
      ..
    })) if got == expected
  ));
  expected
}

/// Asserts that settling an already-settled entry or an out-of-range entry index returns
/// `Some(unpack::Refusal::UnsettledEntry { .. })` with zero settled objects and zero leaked holds.
fn assert_duplicate_and_out_of_range_settle_refused(
  request: &[u8],
  base_offset: u64,
  repository: &Repo,
) {
  let (mut admission, mut session, _, group, _, _) = deferred_pair_session(request, repository);
  let mut verified = group.items;
  let mut dup = verified.pop().unwrap();
  let base = verified.pop().unwrap();

  let (settled_base, err_base) = session.settle_deferred(vec![base], repository, &mut admission);
  assert_eq!((err_base, settled_base.len()), (None, 1));
  for item in settled_base {
    admission.release(item.hold);
  }

  let before_dup = admission.left();
  let dup_hold_bytes = dup.hold.bytes();
  dup.at = 0;
  let (settled_dup, err_dup) = session.settle_deferred(vec![dup], repository, &mut admission);
  assert_eq!(
    (err_dup, settled_dup.is_empty(), admission.left()),
    (
      Some(crate::unpack::Refusal::UnsettledEntry { at: base_offset }),
      true,
      before_dup + dup_hold_bytes,
    )
  );
  assert_out_of_range_settle_refused(&mut session, repository, &mut admission);
}

/// Asserts that settling an out-of-range entry index returns `UnsettledEntry { at: 0 }` and
/// releases its admission hold cleanly.
fn assert_out_of_range_settle_refused(
  session: &mut Session<'static, &'static super::HideRefs>,
  repository: &Repo,
  admission: &mut crate::Admission,
) {
  let oob_hold = admission.hold(8).unwrap();
  let before_oob = admission.left();
  let oob = crate::receive::VerifiedObject {
    at: 99,
    offset: 123,
    stored: 8,
    crc: 0,
    kind: crate::object_name::Kind::Blob,
    depth: 0,
    hold: oob_hold,
    outcome: Ok(crate::receive::VerifiedBody {
      id: crate::object_name::ObjectId::null(crate::object_name::ObjectFormat::Sha1),
      content_id: slates_vcs::ContentId::of(b""),
      content_len: 0,
      content: Vec::new(),
      fsck_refusal: None,
      special: Vec::new(),
      meta: None,
    }),
  };
  let (settled_oob, err_oob) = session.settle_deferred(vec![oob], repository, admission);
  assert_eq!(
    (err_oob, settled_oob.is_empty(), admission.left()),
    (
      Some(crate::unpack::Refusal::UnsettledEntry { at: 0 }),
      true,
      before_oob + 8,
    )
  );
}

/// Runs `request` through worker-grouped deferred checking (`TreeEdgeSet` + `PushedMeta`),
/// returning `(reachability, walk_counters, content_reads)`.
fn run_group_reachability(
  advertised: &crate::receive::Advertised<'_>,
  request: &[u8],
  repository: &Repo,
) -> (
  crate::store::PushReachability,
  crate::receive::WalkCounters,
  u64,
) {
  let mut admission = unbounded();
  let mut session = Session::new(advertised, &HIDDEN);
  let mut site = MetaCountingSite::new(repository);
  let mut batch = crate::unpack::DeferredBatch::default();
  let mut deferred_error = None;
  let mut checked = false;
  for piece in request.chunks(67) {
    match session
      .input_deferred(piece, &mut site, &mut admission, &mut batch)
      .unwrap()
    {
      crate::receive::DeferredInput::More => {
        flush_group_batch(
          &mut session,
          &mut site,
          &mut admission,
          &mut batch,
          &mut deferred_error,
        );
      }
      crate::receive::DeferredInput::Ready => {
        checked = true;
        break;
      }
      crate::receive::DeferredInput::PackEnded(read) => {
        flush_group_batch(
          &mut session,
          &mut site,
          &mut admission,
          &mut batch,
          &mut deferred_error,
        );
        let read = deferred_error.take().map_or(read, Err);
        checked = session
          .finish_deferred(read, &mut site, &mut admission)
          .unwrap();
        break;
      }
    }
  }
  assert!(checked, "deferred push must finish into checking");
  finish_group_resolve_and_check(
    &mut session,
    &mut site,
    repository,
    &mut admission,
    &mut batch,
  );
  let reachability = session.checked().expect("checked").reachability.clone();
  (
    reachability,
    session.walk_counters(),
    site.content_calls.get(),
  )
}

/// Runs `request` through serial `Session::input` (no `TreeEdgeSet`), returning `reachability`.
fn run_serial_reachability(
  advertised: &crate::receive::Advertised<'_>,
  request: &[u8],
  repository: &Repo,
) -> crate::store::PushReachability {
  let mut admission = unbounded();
  let mut session = Session::new(advertised, &HIDDEN);
  let ready = session.input(request, repository, &mut admission).unwrap();
  assert!(ready, "serial push must finish pack");
  while session.is_checking() {
    let mut clock = Still;
    session
      .check_turn(
        repository,
        &mut admission,
        crate::store::hook_view::Quantum {
          clock: &mut clock,
          ns: u64::MAX,
        },
      )
      .unwrap();
  }
  session.checked().expect("checked").reachability.clone()
}

/// Asserts that worker-grouped `Pass::TreeTargets` + `PushedMeta` checking produces `expected`
/// reachability matching serial fallback with zero object body reads and expected counters.
fn assert_group_reachability_parity(
  advertised: &crate::receive::Advertised<'_>,
  request: &[u8],
  repo: &Repo,
  expected: crate::store::PushReachability,
  min_trees: u64,
) {
  let (reach, counters, reads) = run_group_reachability(advertised, request, repo);
  assert_eq!(
    (reads, counters.meta_judged, counters.trees_skipped, reach),
    (0, 2, min_trees, expected.clone())
  );
  assert!(counters.tree_targets_verified >= min_trees);
  assert_eq!(run_serial_reachability(advertised, request, repo), expected);
}

/// W4-B × A-956 parity gate: do run clean, orphan-tree, and orphan-blob pushes through
/// worker-grouped `Pass::TreeTargets` (`TreeEdgeSet`) + `PushedMeta` zero-reinflate checking and
/// compare `Checked::reachability` against serial fallback checking. Expect: non-zero
/// `meta_judged`, `tree_targets_verified`, and `trees_skipped`, zero `content()` reads, exact
/// `Roots([tag_id])` on the clean push, and `HasUnreachable` on both orphan packs matching serial.
#[test]
fn tree_edge_set_reachability_matches_fallback_for_clean_and_orphan_pushes() {
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  use crate::store::PushReachability;

  let format = ObjectFormat::Sha1;
  let advertised = crate::receive::Advertised {
    format,
    ..ADVERTISED
  };
  let empty_pack = crate::pack::of_whole(format, core::iter::empty()).unwrap();
  let repo = Repo::from_pack(&empty_pack);
  let zero = ObjectId::null(format);

  let blob = b"leaf blob\n".to_vec();
  let blob_id = name_of(format, Kind::Blob, &blob).unwrap();
  let sub_tree = make_tree(&[(b"100644", b"a.txt", blob_id)]);
  let sub_tree_id = name_of(format, Kind::Tree, &sub_tree).unwrap();
  let root_tree = make_tree(&[(b"40000", b"dir", sub_tree_id)]);
  let root_tree_id = name_of(format, Kind::Tree, &root_tree).unwrap();
  let commit = make_commit(root_tree_id, &[], "clean\n");
  let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
  let tag = make_tag(commit_id, "commit", "v1");
  let tag_id = name_of(format, Kind::Tag, &tag).unwrap();

  let clean_req = build_push_request(
    format,
    &[],
    &[
      (zero, commit_id, b"refs/heads/main"),
      (zero, tag_id, b"refs/tags/v1"),
    ],
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &sub_tree),
      (Kind::Tree, &root_tree),
      (Kind::Commit, &commit),
      (Kind::Tag, &tag),
    ],
  );
  assert_group_reachability_parity(
    &advertised,
    &clean_req,
    &repo,
    PushReachability::Roots(vec![tag_id]),
    2,
  );

  let orphan_blob = b"orphan blob\n".to_vec();
  let orphan_blob_id = name_of(format, Kind::Blob, &orphan_blob).unwrap();
  let orphan_tree = make_tree(&[(b"100644", b"orphan.txt", orphan_blob_id)]);
  let orphan_tree_req = build_push_request(
    format,
    &[],
    &[(zero, tag_id, b"refs/tags/v1")],
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &sub_tree),
      (Kind::Tree, &root_tree),
      (Kind::Commit, &commit),
      (Kind::Tag, &tag),
      (Kind::Blob, &orphan_blob),
      (Kind::Tree, &orphan_tree),
    ],
  );
  assert_group_reachability_parity(
    &advertised,
    &orphan_tree_req,
    &repo,
    PushReachability::HasUnreachable,
    3,
  );

  let orphan_blob_req = build_push_request(
    format,
    &[],
    &[(zero, tag_id, b"refs/tags/v1")],
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &sub_tree),
      (Kind::Tree, &root_tree),
      (Kind::Commit, &commit),
      (Kind::Tag, &tag),
      (Kind::Blob, &orphan_blob),
    ],
  );
  assert_group_reachability_parity(
    &advertised,
    &orphan_blob_req,
    &repo,
    PushReachability::HasUnreachable,
    2,
  );
}

/// Helper: builds a simple insert-only delta replacing `source_len` bytes with `target`.
fn build_insert_delta(source_len: usize, target: &[u8]) -> Vec<u8> {
  let mut delta = Vec::new();
  crate::delta::write_sizes(
    crate::delta::Sizes {
      source: crate::to_u64(source_len),
      target: crate::to_u64(target.len()),
    },
    &mut delta,
  );
  for chunk in target.chunks(127) {
    crate::delta::write_insert(chunk, &mut delta);
  }
  delta
}

/// Helper: writes a pack entry (`header` + zlib-deflated `payload`) into `writer` at `offset`,
/// returning `(entry_offset, next_offset)`.
fn write_pack_entry(
  writer: &mut crate::pack::Writer<'_, Vec<u8>>,
  offset: u64,
  header: crate::entry::Header,
  payload: &[u8],
) -> (u64, u64) {
  use crate::out::Out as _;
  let mut compressed = Vec::new();
  let mut enc = flate2::write::ZlibEncoder::new(&mut compressed, flate2::Compression::fast());
  std::io::Write::write_all(&mut enc, payload).unwrap();
  enc.finish().unwrap();
  let mut hdr = Vec::new();
  crate::entry::write(header, offset, &mut hdr).unwrap();
  writer.put(&hdr);
  writer.put(&compressed);
  let next = offset + crate::to_u64(hdr.len()) + crate::to_u64(compressed.len());
  (offset, next)
}

/// Helper: builds a receive-pack request wrapping `pack`.
fn w12_request_with_pack(
  commands: &[(
    crate::object_name::ObjectId,
    crate::object_name::ObjectId,
    &[u8],
  )],
  pack: &[u8],
) -> Vec<u8> {
  let mut req = Vec::new();
  for (idx, (old, new, name)) in commands.iter().enumerate() {
    let mut line = Vec::new();
    line.extend_from_slice(old.to_string().as_bytes());
    line.push(b' ');
    line.extend_from_slice(new.to_string().as_bytes());
    line.push(b' ');
    line.extend_from_slice(name);
    if idx == 0 {
      line.push(0);
      line.extend_from_slice(b"report-status ofs-delta");
    }
    line.push(b'\n');
    crate::pktline::write(crate::pktline::Packet::Data(&line), &mut req).unwrap();
  }
  crate::pktline::write(crate::pktline::Packet::Flush, &mut req).unwrap();
  req.extend_from_slice(pack);
  req
}

/// Helper: builds a single-entry Git tree payload.
fn w12_tree_bytes(mode: &[u8], name: &[u8], id: &crate::object_name::ObjectId) -> Vec<u8> {
  let mut out = Vec::new();
  out.extend_from_slice(mode);
  out.push(b' ');
  out.extend_from_slice(name);
  out.push(0);
  out.extend_from_slice(id.as_bytes());
  out
}

/// Helper: builds a valid Git commit payload.
fn w12_commit_bytes(tree: &crate::object_name::ObjectId, message: &str) -> Vec<u8> {
  format!("tree {tree}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\n{message}\n")
    .into_bytes()
}

/// Terminal outcome of raw pack intake in Wave 12.2 tests.
type RawTerminal = Result<(crate::object_name::ObjectId, u64), (u64, crate::unpack::Refusal)>;

/// Accumulates raw-pack test state across the Wave 12.2 pipeline stages.
struct W12RawDriver<'a, H> {
  format: crate::object_name::ObjectFormat,
  worker_admission: u64,
  repo: &'a Repo,
  session: Session<'a, H>,
  site: MetaCountingSite<'a, Repo>,
  admission: crate::Admission,
  compressed_map: std::collections::HashMap<u64, (Vec<u8>, usize)>,
  settled_bytes: std::collections::HashMap<crate::object_name::ObjectId, Vec<u8>>,
  deferred_error: Option<(u64, crate::unpack::Refusal)>,
  delta_objects: usize,
}

impl<'a, H: crate::receive::HiddenRefs> W12RawDriver<'a, H> {
  fn record_error(&mut self, err: (u64, crate::unpack::Refusal)) {
    self.deferred_error = Some(crate::unpack::pick_earlier_refusal(
      self.deferred_error,
      err,
    ));
  }

  fn feed_request(&mut self, request: &[u8]) -> Option<Vec<u8>> {
    let mut pack_bytes = Vec::new();
    for chunk in request.chunks(128) {
      match self
        .session
        .input_request_only(chunk, &mut self.site, &mut self.admission)
        .unwrap()
      {
        crate::receive::RequestInput::More => {}
        crate::receive::RequestInput::Ready => return None,
        crate::receive::RequestInput::PackBegun { pack_start } => {
          let slice = &chunk[pack_start..];
          self
            .session
            .note_pack_bytes(slice.len(), &mut self.admission)
            .unwrap();
          pack_bytes.extend_from_slice(slice);
        }
      }
    }
    Some(pack_bytes)
  }

  fn read_raw_batches(
    &mut self,
    pack_bytes: &[u8],
    raw_batch_cap: u64,
  ) -> (Vec<crate::unpack::RawBatch>, RawTerminal) {
    use crate::unpack::{RawBatch, RawPackReader, RawStatus};
    let mut raw_reader = RawPackReader::new(self.format, self.admission.left(), 4 << 20);
    let mut pos = 0usize;
    let mut raw_batch = RawBatch::default();
    let mut batches = Vec::new();
    let mut terminal = None;
    while pos < pack_bytes.len() && terminal.is_none() {
      match raw_reader.read_raw(&pack_bytes[pos..], &mut raw_batch, raw_batch_cap) {
        Ok(step) => {
          pos += step.consumed;
          match step.status {
            RawStatus::NeedMore => break,
            RawStatus::BatchFull => batches.push(core::mem::take(&mut raw_batch)),
            RawStatus::Done { checksum, at } => {
              terminal = Some(Ok((checksum, at)));
            }
          }
        }
        Err(err) => {
          self.record_error(err);
          terminal = Some(Err(err));
        }
      }
    }
    if !raw_batch.is_empty() {
      batches.push(raw_batch);
    }
    let terminal = terminal.unwrap_or_else(|| {
      let end = raw_reader.finish_eof();
      if let Err(err) = end {
        self.record_error(err);
      }
      end
    });
    (batches, terminal)
  }

  fn ingest_batches(
    &mut self,
    batches: Vec<crate::unpack::RawBatch>,
  ) -> Vec<crate::unpack::Unverified> {
    let mut unverified_wholes = Vec::new();
    for batch in batches {
      if let Some(objs) = batch.objects_declared
        && let Err(err) = self.session.begin_raw_pack(objs, &mut self.admission)
      {
        self.record_error((0, err));
      }
      for entry in batch.entries {
        let (start, len) = entry.compressed_range;
        if len > 0 {
          self.compressed_map.insert(
            entry.offset,
            (
              batch.compressed_wholes[start..start + len].to_vec(),
              entry.payload.len(),
            ),
          );
        }
        let off = entry.offset;
        match self.session.ingest_raw_entry(entry, &mut self.admission) {
          Ok(Some(whole)) => unverified_wholes.push(whole),
          Ok(None) => {}
          Err(err) => self.record_error((err.pack_offset().unwrap_or(off), err)),
        }
      }
    }
    unverified_wholes
  }

  fn verify_and_settle_wholes(&mut self, wholes: Vec<crate::unpack::Unverified>) {
    if wholes.is_empty() {
      return;
    }
    let verified =
      crate::receive::verify_unpacked_group_drop_blobs(self.format, self.admission.left(), wholes);
    let (settled, err) =
      self
        .session
        .settle_deferred_group(verified, self.repo, &mut self.admission);
    if let Some(err) = err {
      self.record_error((err.pack_offset().unwrap_or(u64::MAX), err));
    }
    for obj in settled {
      self.settled_bytes.insert(obj.placed.id, obj.content);
      self.admission.release(obj.hold);
    }
  }

  fn run_delta_tree(
    &mut self,
    mut tree: crate::unpack::ExtractedDeltaTree,
    root_bytes: crate::unpack::DeltaTreeRootBytes,
  ) {
    let holds = core::mem::take(&mut tree.holds);
    let task = crate::unpack::DeltaTreeTask {
      format: self.format,
      worker_admission: self.worker_admission,
      room: self.admission.left(),
      root_at: tree.root_at,
      root_offset: tree.root_offset,
      root_kind: tree.root_kind,
      root_id: tree.root_id,
      root_depth: tree.root_depth,
      root_bytes,
      nodes: tree.nodes,
      weight: tree.delta_bytes.max(1),
    };
    let verified = crate::receive::verify_delta_tree(task);
    self.delta_objects += verified.items.len();
    let (settled, err) = self
      .session
      .settle_delta_tree(verified, self.repo, &mut self.admission);
    if let Some(err) = err {
      self.record_error(err);
    }
    for obj in settled {
      if !obj.content.is_empty() {
        self.settled_bytes.insert(obj.placed.id, obj.content);
      }
      self.admission.release(obj.hold);
    }
    for hold in holds {
      self.admission.release(hold);
    }
  }

  fn run_ofs_forest(&mut self) {
    use crate::unpack::DeltaTreeRootBytes;
    match self.session.extract_ofs_delta_forest() {
      Ok(trees) => {
        for tree in trees {
          let root_bytes = if let Some((zlib, size)) = tree
            .root_offset
            .and_then(|offset| self.compressed_map.get(&offset).cloned())
          {
            DeltaTreeRootBytes::Compressed { zlib, size }
          } else {
            DeltaTreeRootBytes::Raw(
              self
                .settled_bytes
                .get(&tree.root_id)
                .cloned()
                .unwrap_or_default(),
            )
          };
          self.run_delta_tree(tree, root_bytes);
        }
      }
      Err(err) => self.record_error(err),
    }
  }

  fn finish_raw_intake(&mut self, terminal: RawTerminal) {
    let read = match self.deferred_error.take() {
      Some((_, err)) => {
        self.session.release_waiting_holds(&mut self.admission);
        Err(err)
      }
      None => match terminal {
        Ok((checksum, at)) => {
          self.session.complete_raw_trailer(checksum, at);
          Ok(())
        }
        Err((_, err)) => {
          self.session.release_waiting_holds(&mut self.admission);
          Err(err)
        }
      },
    };
    let _ = self
      .session
      .finish_deferred(read, &mut self.site, &mut self.admission)
      .unwrap();
  }

  fn run_outside_step(
    &mut self,
    outside_stopped: &mut crate::away::WaitOnce<(usize, u64)>,
  ) -> bool {
    use crate::unpack::{DeltaTreeRootBytes, OutsideExtract};
    match self
      .session
      .extract_outside_delta_forest(self.repo, &mut self.admission, outside_stopped)
      .unwrap()
    {
      OutsideExtract::Trees(trees) => {
        for (tree, base_bytes, base_hold) in trees {
          self.run_delta_tree(tree, DeltaTreeRootBytes::Raw(base_bytes));
          self.admission.release(base_hold);
        }
        true
      }
      OutsideExtract::None => {
        if let Some(err) = self.session.first_unresolved_refusal() {
          self.session.release_waiting_holds(&mut self.admission);
          self
            .session
            .finish_resolving_with_error(err, &mut self.site, &mut self.admission);
        }
        false
      }
      OutsideExtract::Away => false,
    }
  }

  fn resolve_ref_and_outside(&mut self) {
    use crate::receive::Repository as _;
    use crate::unpack::DeltaTreeRootBytes;
    let mut outside_stopped = crate::away::WaitOnce::default();
    while self.session.is_resolving() {
      if let Some((_, err)) = self.deferred_error.take() {
        self.session.release_waiting_holds(&mut self.admission);
        self
          .session
          .finish_resolving_with_error(err, &mut self.site, &mut self.admission);
        break;
      }
      if !self.session.has_waiting_deltas() {
        let mut batch = crate::unpack::DeferredBatch::default();
        let mut clock = Still;
        let q = crate::store::hook_view::Quantum {
          clock: &mut clock,
          ns: u64::MAX,
        };
        let _ = self
          .session
          .resolve_turn_deferred(&mut self.site, &mut self.admission, &mut batch, (1, q))
          .unwrap();
        break;
      }
      let ref_trees = self.session.extract_ref_delta_forest().unwrap();
      if !ref_trees.is_empty() {
        for tree in ref_trees {
          let raw = self
            .settled_bytes
            .get(&tree.root_id)
            .cloned()
            .or_else(|| self.repo.object(&tree.root_id).map(|(_, b)| b.to_vec()))
            .unwrap_or_default();
          self.run_delta_tree(tree, DeltaTreeRootBytes::Raw(raw));
        }
        continue;
      }
      if !self.run_outside_step(&mut outside_stopped) {
        break;
      }
    }
  }

  fn finish_check(&mut self) {
    while self.session.is_checking() {
      let mut clock = Still;
      let q = crate::store::hook_view::Quantum {
        clock: &mut clock,
        ns: u64::MAX,
      };
      self
        .session
        .check_turn_with((self.repo, &self.site), &mut self.admission, q)
        .unwrap();
    }
  }
}

/// Helper: runs a pack through the Wave 12.2 `RawPackReader` + 2-pass `OFS_DELTA` -> `REF_DELTA`
/// + thin external base pipeline, returning `(checked_unpacked, total_delta_objects)`.
fn run_w12_b1_raw_pipeline(
  advertised: &crate::receive::Advertised<'_>,
  request: &[u8],
  repo: &Repo,
  worker_admission: u64,
  raw_batch_cap: u64,
) -> (
  Result<crate::unpack::Kept, crate::receive::PackRefused>,
  usize,
) {
  let mut driver = W12RawDriver {
    format: advertised.format,
    worker_admission,
    repo,
    session: Session::new(advertised, &HIDDEN),
    site: MetaCountingSite::new(repo),
    admission: unbounded(),
    compressed_map: std::collections::HashMap::new(),
    settled_bytes: std::collections::HashMap::new(),
    deferred_error: None,
    delta_objects: 0,
  };
  let Some(pack_bytes) = driver.feed_request(request) else {
    return (
      driver.session.checked().unwrap().unpacked.clone().unwrap(),
      0,
    );
  };
  let (batches, terminal) = driver.read_raw_batches(&pack_bytes, raw_batch_cap);
  let wholes = driver.ingest_batches(batches);
  driver.verify_and_settle_wholes(wholes);
  driver.run_ofs_forest();
  driver.finish_raw_intake(terminal);
  driver.resolve_ref_and_outside();
  driver.finish_check();
  (
    driver.session.checked().unwrap().unpacked.clone().unwrap(),
    driver.delta_objects,
  )
}

/// Wave 12.2 oracle: differential parity + deep `depth = 200` `OFS_DELTA` chain under tight
/// worker admission (O(1) ancestor drop, zero hardcoded depth limit, R3).
#[test]
fn w12_b1_deep_200_ofs_delta_chain_parity_and_bounded_worker_admission() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let advertised = crate::receive::Advertised {
    format,
    atomic: false,
    ofs_delta: true,
    push_options: false,
    session_id: None,
    agent: b"slates/test",
  };
  let mut base = vec![b'a'; 4096];
  let mut blobs = vec![base.clone()];
  for step in 0..200usize {
    let mut next = base.clone();
    next[step % 4096] = u8::try_from((step % 250) + 1).unwrap();
    blobs.push(next.clone());
    base = next;
  }
  let tip_blob_id = name_of(format, Kind::Blob, blobs.last().unwrap()).unwrap();
  let tree = w12_tree_bytes(b"100644", b"deep.txt", &tip_blob_id);
  let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
  let commit = w12_commit_bytes(&tree_id, "deep 200");
  let commit_id = name_of(format, Kind::Commit, &commit).unwrap();

  let total_objs = u32::try_from(blobs.len() + 2).unwrap();
  let mut pack = Vec::new();
  {
    let mut writer = crate::pack::Writer::new(format, total_objs, &mut pack);
    let (mut prev_off, mut next_off) = write_pack_entry(
      &mut writer,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: u64::try_from(blobs[0].len()).unwrap(),
      },
      &blobs[0],
    );
    for idx in 1..blobs.len() {
      let delta = build_insert_delta(blobs[idx - 1].len(), &blobs[idx]);
      let (entry_off, after) = write_pack_entry(
        &mut writer,
        next_off,
        Header {
          representation: Representation::OfsDelta { base: prev_off },
          size: u64::try_from(delta.len()).unwrap(),
        },
        &delta,
      );
      prev_off = entry_off;
      next_off = after;
    }
    let (_, after_tree) = write_pack_entry(
      &mut writer,
      next_off,
      Header {
        representation: Representation::Whole(Kind::Tree),
        size: u64::try_from(tree.len()).unwrap(),
      },
      &tree,
    );
    let _ = write_pack_entry(
      &mut writer,
      after_tree,
      Header {
        representation: Representation::Whole(Kind::Commit),
        size: u64::try_from(commit.len()).unwrap(),
      },
      &commit,
    );
    writer.finish().unwrap();
  }

  let req = w12_request_with_pack(&[(zero, commit_id, b"refs/heads/main")], &pack);
  let repo = Repo::default();
  let (raw_unpacked, delta_count) =
    run_w12_b1_raw_pipeline(&advertised, &req, &repo, 128 * 1024, 4096);
  let raw_kept =
    raw_unpacked.expect("200-deep 800 KiB chain must succeed under 128 KiB worker admission");
  assert_eq!(delta_count, 200);
  assert_eq!(raw_kept.objects.len(), 203);

  let mut serial_adm = unbounded();
  let mut serial = Session::new(&advertised, &HIDDEN);
  assert!(serial.input(&req, &repo, &mut serial_adm).unwrap());
  while serial.is_checking() {
    let mut clock = Still;
    let q = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    serial.check_turn(&repo, &mut serial_adm, q).unwrap();
  }
  let serial_kept = serial.checked().unwrap().unpacked.clone().unwrap().unwrap();
  assert_eq!(raw_kept, serial_kept);
}

/// Wave 12.2 oracle: mixed thin-pack external base -> `REF_DELTA` -> `OFS_DELTA` -> `REF_DELTA`
/// chain parity against serial `Session::input`.
#[test]
fn w12_b1_mixed_thin_ref_ofs_delta_chain_matches_serial_oracle() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let advertised = crate::receive::Advertised {
    format,
    atomic: false,
    ofs_delta: true,
    push_options: false,
    session_id: None,
    agent: b"slates/test",
  };
  let dummy_blob = b"mixed-chain-blob";
  let dummy_blob_id = name_of(format, Kind::Blob, dummy_blob).unwrap();
  let tree = w12_tree_bytes(b"100644", b"mixed.txt", &dummy_blob_id);
  let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
  let ext_base = w12_commit_bytes(&tree_id, "external-repo-base-commit");
  let mut repo = Repo::default();
  let ext_id = repo.with(Kind::Commit, &ext_base);

  let d1_bytes = w12_commit_bytes(&tree_id, "step1-ref-on-thin");
  let d1_id = name_of(format, Kind::Commit, &d1_bytes).unwrap();
  let d2_bytes = w12_commit_bytes(&tree_id, "step2-ofs-on-ref");
  let d2_id = name_of(format, Kind::Commit, &d2_bytes).unwrap();
  let d3_bytes = w12_commit_bytes(&tree_id, "step3-ref-on-ofs");
  let d3_id = name_of(format, Kind::Commit, &d3_bytes).unwrap();
  let commit_id = d3_id;

  let d1 = build_insert_delta(ext_base.len(), &d1_bytes);
  let d2 = build_insert_delta(d1_bytes.len(), &d2_bytes);
  let d3 = build_insert_delta(d2_bytes.len(), &d3_bytes);

  let mut pack = Vec::new();
  {
    let mut writer = crate::pack::Writer::new(format, 5, &mut pack);
    let (d1_off, next) = write_pack_entry(
      &mut writer,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::RefDelta { base: ext_id },
        size: u64::try_from(d1.len()).unwrap(),
      },
      &d1,
    );
    let (_, next) = write_pack_entry(
      &mut writer,
      next,
      Header {
        representation: Representation::OfsDelta { base: d1_off },
        size: u64::try_from(d2.len()).unwrap(),
      },
      &d2,
    );
    let (_, next) = write_pack_entry(
      &mut writer,
      next,
      Header {
        representation: Representation::RefDelta { base: d2_id },
        size: u64::try_from(d3.len()).unwrap(),
      },
      &d3,
    );
    let (_, next) = write_pack_entry(
      &mut writer,
      next,
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: u64::try_from(dummy_blob.len()).unwrap(),
      },
      dummy_blob,
    );
    let _ = write_pack_entry(
      &mut writer,
      next,
      Header {
        representation: Representation::Whole(Kind::Tree),
        size: u64::try_from(tree.len()).unwrap(),
      },
      &tree,
    );
    writer.finish().unwrap();
  }

  let req = w12_request_with_pack(&[(zero, commit_id, b"refs/heads/main")], &pack);
  let (raw_unpacked, delta_count) =
    run_w12_b1_raw_pipeline(&advertised, &req, &repo, 4 << 20, 4096);
  let raw_kept = raw_unpacked.expect("mixed thin->ref->ofs->ref must succeed");
  assert_eq!(delta_count, 3);
  assert!(raw_kept.objects.iter().any(|p| p.id == d1_id));
  assert!(raw_kept.objects.iter().any(|p| p.id == d2_id));
  assert!(raw_kept.objects.iter().any(|p| p.id == d3_id));

  let mut serial_adm = unbounded();
  let mut serial = Session::new(&advertised, &HIDDEN);
  assert!(serial.input(&req, &repo, &mut serial_adm).unwrap());
  while serial.is_checking() {
    let mut clock = Still;
    let q = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    serial.check_turn(&repo, &mut serial_adm, q).unwrap();
  }
  let serial_kept = serial.checked().unwrap().unpacked.clone().unwrap().unwrap();
  assert_eq!(raw_kept, serial_kept);
}

fn w12_sha1_advertised() -> crate::receive::Advertised<'static> {
  crate::receive::Advertised {
    format: crate::object_name::ObjectFormat::Sha1,
    atomic: false,
    ofs_delta: true,
    push_options: false,
    session_id: None,
    agent: b"slates/test",
  }
}

fn w12_drain_checking<H: crate::receive::HiddenRefs>(
  session: &mut Session<'_, H>,
  repo: &Repo,
  site: &MetaCountingSite<'_, Repo>,
  adm: &mut crate::Admission,
) {
  while session.is_checking() {
    let mut clock = Still;
    let q = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    session.check_turn_with((repo, site), adm, q).unwrap();
  }
}

fn w12_ingest_raw_and_settle_wholes<H: crate::receive::HiddenRefs>(
  session: &mut Session<'_, H>,
  pack_slice: &[u8],
  repo: &Repo,
  adm: &mut crate::Admission,
) -> (crate::object_name::ObjectId, u64) {
  use crate::object_name::ObjectFormat;
  session.note_pack_bytes(pack_slice.len(), adm).unwrap();
  let mut raw = crate::unpack::RawPackReader::new(ObjectFormat::Sha1, adm.left(), 1 << 20);
  let mut rb = crate::unpack::RawBatch::default();
  let step = raw.read_raw(pack_slice, &mut rb, 1 << 20).unwrap();
  let crate::unpack::RawStatus::Done { checksum, at } = step.status else {
    panic!("expected Done");
  };
  session
    .begin_raw_pack(rb.objects_declared.unwrap(), adm)
    .unwrap();
  let mut wholes = Vec::new();
  for entry in rb.entries {
    if let Some(u) = session.ingest_raw_entry(entry, adm).unwrap() {
      wholes.push(u);
    }
  }
  let v_wholes =
    crate::receive::verify_unpacked_group_drop_blobs(ObjectFormat::Sha1, adm.left(), wholes);
  let (settled_w, err_w) = session.settle_deferred_group(v_wholes, repo, adm);
  assert!(err_w.is_none());
  for s in settled_w {
    adm.release(s.hold);
  }
  (checksum, at)
}

fn assert_min_offset_delta_beats_corrupt_zlib(
  advertised: &crate::receive::Advertised<'_>,
  repo: &Repo,
) {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  use crate::out::Out as _;
  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let base = b"valid-base-object-bytes";
  let bad_delta = [0x01u8, 0x01u8];
  let mut pack = Vec::new();
  let bad_delta_off;
  {
    let mut writer = crate::pack::Writer::new(format, 3, &mut pack);
    let (base_off, next) = write_pack_entry(
      &mut writer,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: u64::try_from(base.len()).unwrap(),
      },
      base,
    );
    let (delta_off, after_delta) = write_pack_entry(
      &mut writer,
      next,
      Header {
        representation: Representation::OfsDelta { base: base_off },
        size: u64::try_from(bad_delta.len()).unwrap(),
      },
      &bad_delta,
    );
    bad_delta_off = delta_off;
    let mut bad_hdr = Vec::new();
    crate::entry::write(
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: 16,
      },
      after_delta,
      &mut bad_hdr,
    )
    .unwrap();
    writer.put(&bad_hdr);
    writer.put(&[0xff, 0xff, 0xff, 0xff]);
    writer.finish().unwrap();
  }
  let fake_tip = name_of(format, Kind::Blob, base).unwrap();
  let req = w12_request_with_pack(&[(zero, fake_tip, b"refs/heads/main")], &pack);
  let (raw_res, _) = run_w12_b1_raw_pipeline(advertised, &req, repo, 4 << 20, 4096);
  let raw_err = raw_res.expect_err("must fail with earliest delta error");
  assert!(
    matches!(
      raw_err.why,
      crate::receive::PackRefusal::Unpack(crate::unpack::Refusal::Delta { at, .. })
        if at == bad_delta_off
    ),
    "earlier Delta at {bad_delta_off} must beat later Inflate error, got {:?}",
    raw_err.why
  );
}

fn assert_two_delta_fsck_reports_earliest(
  advertised: &crate::receive::Advertised<'_>,
  repo: &Repo,
) {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let fake_tip = name_of(format, Kind::Blob, b"valid-base-object-bytes").unwrap();
  let good_commit = w12_commit_bytes(&fake_tip, "ok");
  let bad_early = b"tree bad-early-hex\nauthor a <a@b> 1 +0000\n\nearly\n";
  let bad_late = b"tree bad-late-hex!\nauthor a <a@b> 2 +0000\n\nlate\n";
  let bad_early_delta = build_insert_delta(good_commit.len(), bad_early);
  let bad_late_delta = build_insert_delta(good_commit.len(), bad_late);
  let mut fsck_pack = Vec::new();
  {
    let mut fw = crate::pack::Writer::new(format, 3, &mut fsck_pack);
    let (gc_off, next) = write_pack_entry(
      &mut fw,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::Whole(Kind::Commit),
        size: u64::try_from(good_commit.len()).unwrap(),
      },
      &good_commit,
    );
    let (_, next) = write_pack_entry(
      &mut fw,
      next,
      Header {
        representation: Representation::OfsDelta { base: gc_off },
        size: u64::try_from(bad_early_delta.len()).unwrap(),
      },
      &bad_early_delta,
    );
    let _ = write_pack_entry(
      &mut fw,
      next,
      Header {
        representation: Representation::OfsDelta { base: gc_off },
        size: u64::try_from(bad_late_delta.len()).unwrap(),
      },
      &bad_late_delta,
    );
    fw.finish().unwrap();
  }
  let bad_early_id = name_of(format, Kind::Commit, bad_early).unwrap();
  let fsck_req = w12_request_with_pack(&[(zero, bad_early_id, b"refs/heads/main")], &fsck_pack);
  let (fsck_res, _) = run_w12_b1_raw_pipeline(advertised, &fsck_req, repo, 4 << 20, 4096);
  let fsck_err = fsck_res.expect_err("corrupt commit delta must fail fsck");
  assert!(
    matches!(fsck_err.why, crate::receive::PackRefusal::Fsck { id, .. } if id == bad_early_id),
    "expected earliest Fsck for {bad_early_id}, got {:?}",
    fsck_err.why
  );
}

fn assert_sha1dc_and_drop_blobs_contract() -> crate::object_name::CollisionAttack {
  use crate::entry::PACK_HEADER_LEN;
  use crate::object_name::{Kind, ObjectFormat, name_of};
  const SHATTERED_1: &[u8] = include_bytes!("../../../fixtures/objects/shattered-1.prefix.bin");
  let mut dc = crate::object_name::Hasher::raw(ObjectFormat::Sha1);
  dc.update(SHATTERED_1);
  let attack = dc
    .finish()
    .expect_err("SHA-1DC must reject SHAttered raw vector");

  let mut adm_col = crate::Admission::new(4 << 20);
  let blob_bytes = b"blob-dropped-by-worker-after-sha1dc";
  let expected_blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, blob_bytes).unwrap();
  let hold_col = adm_col.hold(crate::to_u64(blob_bytes.len())).unwrap();
  let whole_group = crate::receive::verify_unpacked_group_drop_blobs(
    ObjectFormat::Sha1,
    adm_col.left(),
    vec![crate::unpack::Unverified {
      at: 0,
      offset: PACK_HEADER_LEN,
      stored: crate::to_u64(blob_bytes.len()),
      crc: 0,
      kind: Kind::Blob,
      depth: 0,
      content: blob_bytes.to_vec(),
      hold: hold_col,
    }],
  );
  let body = whole_group.items[0]
    .outcome
    .as_ref()
    .expect("valid blob verified");
  assert_eq!(body.id, expected_blob_id);
  assert_eq!(body.content_len, crate::to_u64(blob_bytes.len()));
  assert!(
    body.content.is_empty(),
    "verify_unpacked_group_drop_blobs must drop Kind::Blob bytes"
  );
  for item in whole_group.items {
    adm_col.release(item.hold);
  }
  attack
}

fn assert_settle_delta_tree_propagates_collision(
  advertised: &crate::receive::Advertised<'_>,
  repo: &Repo,
  attack: crate::object_name::CollisionAttack,
) {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let base_blob = b"collision-delta-base";
  let base_id = name_of(format, Kind::Blob, base_blob).unwrap();
  let col_delta = build_insert_delta(base_blob.len(), b"collision-delta-child");
  let mut col_pack = Vec::new();
  let col_delta_off;
  {
    let mut cw = crate::pack::Writer::new(format, 2, &mut col_pack);
    let (b_off, next) = write_pack_entry(
      &mut cw,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: u64::try_from(base_blob.len()).unwrap(),
      },
      base_blob,
    );
    let (d_off, _) = write_pack_entry(
      &mut cw,
      next,
      Header {
        representation: Representation::OfsDelta { base: b_off },
        size: u64::try_from(col_delta.len()).unwrap(),
      },
      &col_delta,
    );
    col_delta_off = d_off;
    cw.finish().unwrap();
  }
  let col_req = w12_request_with_pack(&[(zero, base_id, b"refs/heads/main")], &col_pack);
  let mut sess = Session::new(advertised, &HIDDEN);
  let mut site = MetaCountingSite::new(repo);
  let mut adm = unbounded();
  let crate::receive::RequestInput::PackBegun { pack_start } = sess
    .input_request_only(&col_req, &mut site, &mut adm)
    .unwrap()
  else {
    panic!("expected PackBegun");
  };
  let _ = w12_ingest_raw_and_settle_wholes(&mut sess, &col_req[pack_start..], repo, &mut adm);
  let mut trees = sess.extract_ofs_delta_forest().unwrap();
  assert_eq!(trees.len(), 1);
  let node = &trees[0].nodes[0];
  let collision_refusal = crate::unpack::Refusal::Collision {
    at: col_delta_off,
    attack,
  };
  let col_tree = crate::receive::VerifiedDeltaTree {
    items: vec![crate::receive::VerifiedDeltaItem {
      at: node.at,
      offset: node.offset,
      stored: node.stored,
      crc: node.crc,
      kind: Kind::Blob,
      depth: 1,
      base_id,
      base_offset: Some(PACK_HEADER_LEN),
      outcome: Err(collision_refusal),
    }],
    trees: crate::receive::ChunkTreeTargets::default(),
    first_error: Some((col_delta_off, collision_refusal)),
  };
  let (settled_col, err_col) = sess.settle_delta_tree(col_tree, repo, &mut adm);
  assert!(settled_col.is_empty());
  assert_eq!(err_col, Some((col_delta_off, collision_refusal)));
  for h in core::mem::take(&mut trees[0].holds) {
    adm.release(h);
  }
  let _ = sess
    .finish_deferred(Err(collision_refusal), &mut site, &mut adm)
    .unwrap();
  w12_drain_checking(&mut sess, repo, &site, &mut adm);
  let col_err = sess
    .checked()
    .unwrap()
    .unpacked
    .clone()
    .unwrap()
    .expect_err("collision must refuse pack");
  assert!(
    matches!(
      col_err.why,
      crate::receive::PackRefusal::Unpack(crate::unpack::Refusal::Collision { at, .. })
        if at == col_delta_off
    ),
    "expected Collision at {col_delta_off}, got {:?}",
    col_err.why
  );
}

/// Wave 12.2 hostile-input: deterministic `min-offset` refusal precedence (earlier `OFS_DELTA`
/// error beats later corrupt zlib) + raw SHA-1DC vector rejection & `drop_blobs` contract +
/// `settle_delta_tree` `Refusal::Collision` propagation + `fsck` corruption rejection matching
/// serial `unpack.rs`.
#[test]
fn w12_b1_min_offset_precedence_and_sha1dc_and_fsck_rejection() {
  let advertised = w12_sha1_advertised();
  let repo = Repo::default();
  assert_min_offset_delta_beats_corrupt_zlib(&advertised, &repo);
  assert_two_delta_fsck_reports_earliest(&advertised, &repo);
  let attack = assert_sha1dc_and_drop_blobs_contract();
  assert_settle_delta_tree_propagates_collision(&advertised, &repo, attack);
}

fn assert_raw_header_past_admission_preserves_count() {
  use crate::entry::PACK_HEADER_LEN;
  use crate::object_name::ObjectFormat;
  use crate::unpack::{RawBatch, RawPackReader, Refusal};
  let mut big_hdr = Vec::new();
  {
    let mut w = crate::pack::Writer::new(ObjectFormat::Sha1, 10_000, &mut big_hdr);
    let _ = &mut w;
  }
  let mut raw_hdr = RawPackReader::new(ObjectFormat::Sha1, 1024, 0);
  let mut out_hdr = RawBatch::default();
  let hdr_err = raw_hdr
    .read_raw(&big_hdr, &mut out_hdr, 4096)
    .expect_err("10_000 records must exceed 1024-byte admission");
  assert!(matches!(
    hdr_err,
    (PACK_HEADER_LEN, Refusal::PastAdmission(_))
  ));
  assert_eq!(
    out_hdr.objects_declared,
    Some(10_000),
    "objects_declared must be recorded BEFORE record admission check"
  );
}

fn assert_raw_zip_bomb_flushes_before_second_entry() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat};
  use crate::unpack::{RawBatch, RawPackReader, RawStatus};
  let blob64 = vec![0u8; 64 * 1024];
  let mut two_blobs_pack = Vec::new();
  {
    let mut w = crate::pack::Writer::new(ObjectFormat::Sha1, 2, &mut two_blobs_pack);
    let (_, next) = write_pack_entry(
      &mut w,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: u64::try_from(blob64.len()).unwrap(),
      },
      &blob64,
    );
    let _ = write_pack_entry(
      &mut w,
      next,
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: u64::try_from(blob64.len()).unwrap(),
      },
      &blob64,
    );
    w.finish().unwrap();
  }
  let mut raw_bomb = RawPackReader::new(ObjectFormat::Sha1, 80 * 1024, 0);
  let mut out_bomb = RawBatch::default();
  let step1 = raw_bomb
    .read_raw(&two_blobs_pack, &mut out_bomb, 1 << 20)
    .expect("first 64 KiB blob fits 80 KiB admission");
  assert_eq!(step1.status, RawStatus::BatchFull);
  assert_eq!(
    out_bomb.entries.len(),
    1,
    "must flush after 1 entry before allocating a 2nd 64 KiB blob past 80 KiB admission"
  );
}

fn assert_raw_empty_blobs_batch_cooperatively() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat};
  use crate::unpack::{RawBatch, RawPackReader, RawStatus};
  let mut empty_pack = Vec::new();
  {
    let mut w = crate::pack::Writer::new(ObjectFormat::Sha1, 512, &mut empty_pack);
    let mut off = PACK_HEADER_LEN;
    for _ in 0..512 {
      let (_, next) = write_pack_entry(
        &mut w,
        off,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: 0,
        },
        &[],
      );
      off = next;
    }
    w.finish().unwrap();
  }
  let mut raw_empty = RawPackReader::new(ObjectFormat::Sha1, 4 << 20, 0);
  let mut pos = 0usize;
  let mut batch_count = 0usize;
  let mut total_entries = 0usize;
  let mut cur = RawBatch::default();
  while pos < empty_pack.len() {
    let step = raw_empty
      .read_raw(&empty_pack[pos..], &mut cur, 4096)
      .expect("empty blobs pack valid");
    pos += step.consumed;
    if !cur.entries.is_empty()
      && matches!(step.status, RawStatus::BatchFull | RawStatus::Done { .. })
    {
      batch_count += 1;
      total_entries += cur.entries.len();
      cur = RawBatch::default();
    }
    if !matches!(step.status, RawStatus::BatchFull) {
      break;
    }
  }
  assert_eq!(total_entries, 512);
  assert!(
    batch_count > 1,
    "512 empty blobs with 4 KiB cap must yield multiple batches, got {batch_count}"
  );
}

fn assert_deferred_batch_charges_empty_blob_footprint() {
  use crate::entry::PACK_HEADER_LEN;
  use crate::object_name::Kind;
  use crate::unpack::{DeferredBatch, Unverified};
  let mut db = DeferredBatch::default();
  let mut adm = crate::Admission::new(1024);
  for idx in 0..16usize {
    db.push(Unverified {
      at: idx,
      offset: PACK_HEADER_LEN,
      stored: 8,
      crc: 0,
      kind: Kind::Blob,
      depth: 0,
      content: Vec::new(),
      hold: adm.hold(0).unwrap(),
    });
  }
  assert!(
    db.bytes() >= u64::try_from(16 * core::mem::size_of::<Unverified>()).unwrap(),
    "DeferredBatch must charge structural size_of::<Unverified>() for empty blobs"
  );
  db.release_all(&mut adm);
}

/// R1 regression (Items 1a, 2, 3): `RawPackReader` enforces `batch_byte_cap` and `admission` BEFORE
/// allocating the next entry, preserves `objects_declared` on header `PastAdmission`, and counts
/// structural entry footprint for 0-byte empty blobs in both `RawPackReader` and `DeferredBatch`.
#[test]
fn w12_b1_r1_raw_pack_reader_bounds_zip_bomb_and_empty_blobs_and_header_count() {
  assert_raw_header_past_admission_preserves_count();
  assert_raw_zip_bomb_flushes_before_second_entry();
  assert_raw_empty_blobs_batch_cooperatively();
  assert_deferred_batch_charges_empty_blob_footprint();
}

/// R1 regression (Item 4): `inflate_compressed_entry` loops to `StreamEnd` across multi-block
/// streams, refuses overlong output with `LongerThanSize`, and rejects trailing bytes past
/// `StreamEnd`.
#[test]
fn w12_b1_r1_inflate_compressed_entry_multistep_overlong_and_trailing() {
  use crate::unpack::{Refusal, inflate_compressed_entry};

  let encode_zlib = |data: &[u8]| -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = flate2::write::ZlibEncoder::new(&mut out, flate2::Compression::none());
    std::io::Write::write_all(&mut enc, data).unwrap();
    enc.finish().unwrap();
    out
  };

  // Multi-block stored zlib stream (> 65_535 bytes so multiple stored blocks + trailing Adler-32).
  let payload: Vec<u8> = (0..131_072u32)
    .map(|i| u8::try_from((i * 17 + 3) & 0xff).unwrap())
    .collect();
  let compressed = encode_zlib(&payload);
  let inflated = inflate_compressed_entry(&compressed, payload.len(), 12)
    .expect("multi-block stored zlib must inflate cleanly");
  assert_eq!(inflated, payload);

  // Overlong stream (valid zlib for 128 bytes, expected_size = 64 -> LongerThanSize).
  let small = vec![b'x'; 128];
  let small_z = encode_zlib(&small);
  let over = inflate_compressed_entry(&small_z, 64, 42);
  assert!(
    matches!(over, Err(Refusal::LongerThanSize { at: 42, size: 64 })),
    "expected LongerThanSize, got {over:?}"
  );

  // Trailing garbage past StreamEnd -> TrailingBytes.
  let mut with_garbage = small_z.clone();
  with_garbage.extend_from_slice(&[0xde, 0xad]);
  let trailing = inflate_compressed_entry(&with_garbage, 128, 99);
  assert!(
    matches!(trailing, Err(Refusal::TrailingBytes { .. })),
    "expected TrailingBytes, got {trailing:?}"
  );

  // Truncated zlib stream before StreamEnd -> Truncated.
  let truncated = inflate_compressed_entry(&small_z[..small_z.len() - 4], 128, 105);
  assert!(
    matches!(truncated, Err(Refusal::Truncated { at: 105 })),
    "expected Truncated at 105, got {truncated:?}"
  );

  // Valid zlib stream shorter than declared size -> ShorterThanSize.
  let shorter = inflate_compressed_entry(&small_z, 256, 111);
  assert!(
    matches!(
      shorter,
      Err(Refusal::ShorterThanSize {
        at: 111,
        inflated: 128,
        size: 256,
      })
    ),
    "expected ShorterThanSize at 111, got {shorter:?}"
  );
}

struct ScriptedOutside {
  b1: (crate::object_name::ObjectId, Vec<u8>),
  b2: (crate::object_name::ObjectId, Vec<u8>),
  b2_available: core::cell::Cell<bool>,
  away_id: core::cell::Cell<Option<u64>>,
}

impl crate::unpack::Outside for ScriptedOutside {
  fn object(&self, id: &crate::object_name::ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self.away_id.set(None);
    if *id == self.b1.0 {
      return Some((crate::object_name::Kind::Blob, &self.b1.1));
    }
    if *id == self.b2.0 {
      if self.b2_available.get() {
        return Some((crate::object_name::Kind::Blob, &self.b2.1));
      }
      self.away_id.set(Some(42));
      return None;
    }
    None
  }

  fn away(&self) -> Option<u64> {
    self.away_id.get()
  }
}

fn build_two_ref_delta_fixture() -> (Vec<u8>, ScriptedOutside) {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, name_of};
  let format = ObjectFormat::Sha1;
  let b1_bytes = vec![b'1'; 2048];
  let b2_bytes = vec![b'2'; 2048];
  let b1_id = name_of(format, Kind::Blob, &b1_bytes).unwrap();
  let b2_id = name_of(format, Kind::Blob, &b2_bytes).unwrap();
  let d1 = build_insert_delta(b1_bytes.len(), b"child-1");
  let d2 = build_insert_delta(b2_bytes.len(), b"child-2");
  let mut pack = Vec::new();
  {
    let mut w = crate::pack::Writer::new(format, 2, &mut pack);
    let (_, next) = write_pack_entry(
      &mut w,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::RefDelta { base: b1_id },
        size: u64::try_from(d1.len()).unwrap(),
      },
      &d1,
    );
    let _ = write_pack_entry(
      &mut w,
      next,
      Header {
        representation: Representation::RefDelta { base: b2_id },
        size: u64::try_from(d2.len()).unwrap(),
      },
      &d2,
    );
    w.finish().unwrap();
  }
  let outside = ScriptedOutside {
    b1: (b1_id, b1_bytes),
    b2: (b2_id, b2_bytes),
    b2_available: core::cell::Cell::new(false),
    away_id: core::cell::Cell::new(None),
  };
  (pack, outside)
}

fn ingest_pack_into_raw_reader(pack: &[u8]) -> (crate::unpack::Reader<'static>, crate::Admission) {
  use crate::object_name::ObjectFormat;
  use crate::unpack::{NoIndex, RawBatch, RawPackReader, Reader};
  static NO_INDEX: NoIndex = NoIndex;
  let mut raw = RawPackReader::new(ObjectFormat::Sha1, 1 << 20, 0);
  let mut rb = RawBatch::default();
  let _ = raw.read_raw(pack, &mut rb, 1 << 20).unwrap();
  let mut adm = crate::Admission::new(1 << 20);
  let mut reader = Reader::new(ObjectFormat::Sha1, &NO_INDEX);
  reader
    .begin_raw(rb.objects_declared.unwrap(), &mut adm)
    .unwrap();
  for entry in rb.entries {
    let _ = reader.ingest_raw_entry(entry, &mut adm).unwrap();
  }
  (reader, adm)
}

fn release_outside_wave(
  wave: Vec<(crate::unpack::ExtractedDeltaTree, Vec<u8>, crate::Hold)>,
  base_adm: &mut crate::Admission,
  tree_adm: &mut crate::Admission,
) {
  for (tree, _, base_hold) in wave {
    base_adm.release(base_hold);
    for h in tree.holds {
      tree_adm.release(h);
    }
  }
}

fn assert_outside_partial_away_turns(pack: &[u8], outside: &ScriptedOutside) {
  use crate::unpack::OutsideExtract;
  let (mut reader, mut adm) = ingest_pack_into_raw_reader(pack);
  let mut stopped = crate::away::WaitOnce::default();

  let OutsideExtract::Trees(trees1) = reader
    .extract_outside_delta_forest(outside, &mut adm, &mut stopped)
    .expect("turn 1 must extract b1")
  else {
    panic!("expected Trees for b1");
  };
  assert_eq!(trees1.len(), 1);
  for (tree, _, base_hold) in trees1 {
    adm.release(base_hold);
    for h in tree.holds {
      adm.release(h);
    }
  }

  let turn2 = reader
    .extract_outside_delta_forest(outside, &mut adm, &mut stopped)
    .expect("turn 2 must report Away");
  assert!(
    matches!(turn2, OutsideExtract::Away),
    "turn 2 must report Away for b2 instead of corrupted WaitOnce -> None, got {turn2:?}"
  );

  outside.b2_available.set(true);
  let OutsideExtract::Trees(trees3) = reader
    .extract_outside_delta_forest(outside, &mut adm, &mut stopped)
    .expect("turn 3 must extract b2")
  else {
    panic!("expected Trees for b2");
  };
  assert_eq!(trees3.len(), 1);
  for (tree, _, base_hold) in trees3 {
    adm.release(base_hold);
    for h in tree.holds {
      adm.release(h);
    }
  }
}

/// R1 regression (Item 7): `extract_outside_delta_forest` does not corrupt `WaitOnce` when
/// hitting `Away` after extracting an earlier tree, breaks cleanly as a partial wave on
/// `PastAdmission`, and leaks zero holds on error.
#[test]
fn w12_b1_r1_extract_outside_partial_away_and_partial_admission() {
  use crate::unpack::OutsideExtract;
  let (pack, outside) = build_two_ref_delta_fixture();
  assert_outside_partial_away_turns(&pack, &outside);

  let (mut reader2, mut adm2) = ingest_pack_into_raw_reader(&pack);
  let mut tight_adm = crate::Admission::new(3072);
  let mut stopped2 = crate::away::WaitOnce::default();
  let OutsideExtract::Trees(w1) = reader2
    .extract_outside_delta_forest(&outside, &mut tight_adm, &mut stopped2)
    .expect("partial wave must break cleanly when 2nd base hits PastAdmission")
  else {
    panic!("expected partial Trees wave 1");
  };
  assert_eq!(w1.len(), 1);
  release_outside_wave(w1, &mut tight_adm, &mut adm2);
  assert_eq!(tight_adm.left(), 3072, "base hold released cleanly");
  let OutsideExtract::Trees(w2) = reader2
    .extract_outside_delta_forest(&outside, &mut tight_adm, &mut stopped2)
    .expect("wave 2 succeeds after wave 1 releases holds")
  else {
    panic!("expected wave 2 Trees");
  };
  assert_eq!(w2.len(), 1);
  release_outside_wave(w2, &mut tight_adm, &mut adm2);

  // 1-base PastAdmission when even the first external base exceeds admission: must refuse
  // cleanly with Refusal::PastAdmission and leak zero holds.
  let (mut reader3, mut adm3) = ingest_pack_into_raw_reader(&pack);
  let mut tiny_adm = crate::Admission::new(1024);
  let mut stopped3 = crate::away::WaitOnce::default();
  let err = reader3
    .extract_outside_delta_forest(&outside, &mut tiny_adm, &mut stopped3)
    .expect_err("first external base past admission must fail with PastAdmission");
  assert!(
    matches!(err, (_, crate::unpack::Refusal::PastAdmission(_))),
    "expected PastAdmission, got {err:?}"
  );
  assert_eq!(tiny_adm.left(), 1024, "zero holds leaked on PastAdmission");
  reader3.release_waiting_holds(&mut adm3);
}

fn build_deep_tree_delta_task(worker_admission: u64) -> (crate::unpack::DeltaTreeTask, Vec<u64>) {
  use crate::object_name::{Kind, ObjectFormat, name_of};
  use crate::unpack::{DeltaNode, DeltaTreeRootBytes, DeltaTreeTask};
  let format = ObjectFormat::Sha1;
  let blob_id = name_of(format, Kind::Blob, b"tree-target").unwrap();
  let make_tree = |ver: usize| -> Vec<u8> {
    let mut tree = Vec::new();
    for entry_idx in 0..240usize {
      let name = format!("f-{entry_idx:03}-{ver:04}.txt");
      tree.extend_from_slice(b"100644 ");
      tree.extend_from_slice(name.as_bytes());
      tree.push(0);
      tree.extend_from_slice(blob_id.as_bytes());
    }
    tree
  };
  let root_tree = make_tree(0);
  let root_id = name_of(format, Kind::Tree, &root_tree).unwrap();
  let mut prev = root_tree.clone();
  let mut nodes = Vec::new();
  let mut expected_lens = Vec::new();
  for step in 1..=256usize {
    let cur = make_tree(step);
    let delta = build_insert_delta(prev.len(), &cur);
    expected_lens.push(u64::try_from(cur.len()).unwrap());
    nodes.push(DeltaNode {
      at: step,
      offset: u64::try_from(step * 100).unwrap(),
      stored: u64::try_from(delta.len()).unwrap(),
      crc: 0,
      delta,
      parent_in_tree: step.checked_sub(2),
    });
    prev = cur;
  }
  let task = DeltaTreeTask {
    format,
    worker_admission,
    room: 1 << 20,
    root_at: Some(0),
    root_offset: Some(12),
    root_kind: Kind::Tree,
    root_id,
    root_depth: 0,
    root_bytes: DeltaTreeRootBytes::Raw(root_tree),
    nodes,
    weight: 1,
  };
  (task, expected_lens)
}

/// R1 regression (Item 11): deep non-Blob (`Kind::Tree`) delta chain stays strictly bounded under
/// tight `worker_admission`, preserves exact `content_len` even when cache bytes are dropped, and
/// produces zero uncharged OOM growth.
#[test]
fn w12_b1_r1_verify_delta_tree_deep_non_blob_chain_bounded_under_tight_admission() {
  let worker_admission = 512 * 1024;
  let (task, expected_lens) = build_deep_tree_delta_task(worker_admission);
  let verified = crate::receive::verify_delta_tree(task);
  assert!(
    verified.first_error.is_none(),
    "256-deep tree chain must verify under 512 KiB admission: {:?}",
    verified.first_error
  );
  assert_eq!(verified.items.len(), 256);
  let mut total_retained_bytes = 0u64;
  let mut dropped_count = 0usize;
  for (idx, item) in verified.items.iter().enumerate() {
    let body = item.outcome.as_ref().expect("item verified");
    assert_eq!(body.content_len, expected_lens[idx]);
    assert!(body.fsck_refusal.is_none());
    if body.content.is_empty() {
      dropped_count += 1;
    } else {
      assert_eq!(
        u64::try_from(body.content.len()).unwrap(),
        expected_lens[idx]
      );
      total_retained_bytes += u64::try_from(body.content.len()).unwrap();
    }
  }
  assert!(
    total_retained_bytes <= worker_admission / 2,
    "retained non-blob bytes ({total_retained_bytes}) must stay <= worker_admission/2 ({})",
    worker_admission / 2
  );
  assert!(
    dropped_count > 0,
    "tight worker_admission must drop excess non-blob cache bytes instead of OOMing"
  );
}

fn build_two_corrupt_commit_delta_trees_pack()
-> (Vec<u8>, Vec<u8>, Vec<u8>, crate::object_name::ObjectId) {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, name_of};
  let format = ObjectFormat::Sha1;
  let blob_id = name_of(format, Kind::Blob, b"b").unwrap();
  let root_early = w12_commit_bytes(&blob_id, "root-early");
  let root_late = w12_commit_bytes(&blob_id, "root-late");
  let bad_early = b"tree bad-early-hex\nauthor a <a@b> 1 +0000\n\nearly\n";
  let bad_late = b"tree bad-late-hex!\nauthor a <a@b> 2 +0000\n\nlate\n";
  let bad_early_id = name_of(format, Kind::Commit, bad_early).unwrap();
  let d_early = build_insert_delta(root_early.len(), bad_early);
  let d_late = build_insert_delta(root_late.len(), bad_late);
  let mut pack = Vec::new();
  {
    let mut w = crate::pack::Writer::new(format, 4, &mut pack);
    let (r1_off, next) = write_pack_entry(
      &mut w,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::Whole(Kind::Commit),
        size: u64::try_from(root_early.len()).unwrap(),
      },
      &root_early,
    );
    let (_, next) = write_pack_entry(
      &mut w,
      next,
      Header {
        representation: Representation::OfsDelta { base: r1_off },
        size: u64::try_from(d_early.len()).unwrap(),
      },
      &d_early,
    );
    let (r2_off, next) = write_pack_entry(
      &mut w,
      next,
      Header {
        representation: Representation::Whole(Kind::Commit),
        size: u64::try_from(root_late.len()).unwrap(),
      },
      &root_late,
    );
    let _ = write_pack_entry(
      &mut w,
      next,
      Header {
        representation: Representation::OfsDelta { base: r2_off },
        size: u64::try_from(d_late.len()).unwrap(),
      },
      &d_late,
    );
    w.finish().unwrap();
  }
  (pack, root_early, root_late, bad_early_id)
}

fn settle_verified_tree_releasing_holds<H: crate::receive::HiddenRefs>(
  session: &mut Session<'_, H>,
  verified: crate::receive::VerifiedDeltaTree,
  repo: &Repo,
  adm: &mut crate::Admission,
) {
  let (settled, err) = session.settle_delta_tree(verified, repo, adm);
  assert!(err.is_none());
  for s in settled {
    adm.release(s.hold);
  }
}

/// R1 regression (Item 14): settling a LATER-offset corrupt delta tree BEFORE an EARLIER-offset
/// corrupt delta tree still reports the earliest pack-offset `fsck` refusal.
#[test]
fn w12_b1_r1_out_of_order_two_tree_fsck_reports_earliest_offset() {
  use crate::object_name::{ObjectFormat, ObjectId};
  use crate::unpack::{DeltaTreeRootBytes, DeltaTreeTask};

  let format = ObjectFormat::Sha1;
  let zero = ObjectId::null(format);
  let advertised = w12_sha1_advertised();
  let repo = Repo::default();
  let (pack, root_early, root_late, bad_early_id) = build_two_corrupt_commit_delta_trees_pack();

  let req = w12_request_with_pack(&[(zero, bad_early_id, b"refs/heads/main")], &pack);
  let mut session = Session::new(&advertised, &HIDDEN);
  let mut site = MetaCountingSite::new(&repo);
  let mut adm = unbounded();
  let crate::receive::RequestInput::PackBegun { pack_start } = session
    .input_request_only(&req, &mut site, &mut adm)
    .unwrap()
  else {
    panic!("expected PackBegun");
  };
  let (checksum, at) =
    w12_ingest_raw_and_settle_wholes(&mut session, &req[pack_start..], &repo, &mut adm);
  let trees = session.extract_ofs_delta_forest().unwrap();
  assert_eq!(trees.len(), 2, "must extract 2 separate OFS_DELTA trees");
  let mut verified_trees = Vec::new();
  let mut tree_holds = Vec::new();
  for (mut tree, root) in trees.into_iter().zip([root_early, root_late]) {
    tree_holds.push(core::mem::take(&mut tree.holds));
    verified_trees.push(crate::receive::verify_delta_tree(DeltaTreeTask {
      format,
      worker_admission: 4 << 20,
      room: adm.left(),
      root_at: tree.root_at,
      root_offset: tree.root_offset,
      root_kind: tree.root_kind,
      root_id: tree.root_id,
      root_depth: tree.root_depth,
      root_bytes: DeltaTreeRootBytes::Raw(root),
      nodes: tree.nodes,
      weight: 1,
    }));
  }
  // Explicitly settle LATER tree BEFORE EARLIER tree!
  let late_v = verified_trees.pop().unwrap();
  let early_v = verified_trees.pop().unwrap();
  settle_verified_tree_releasing_holds(&mut session, late_v, &repo, &mut adm);
  settle_verified_tree_releasing_holds(&mut session, early_v, &repo, &mut adm);
  for h in tree_holds.into_iter().flatten() {
    adm.release(h);
  }
  session.complete_raw_trailer(checksum, at);
  let _ = session
    .finish_deferred(Ok(()), &mut site, &mut adm)
    .unwrap();
  let mut clock = Still;
  let q = crate::store::hook_view::Quantum {
    clock: &mut clock,
    ns: u64::MAX,
  };
  let _ = session.resolve_turn_into(&mut site, &mut adm, q).unwrap();
  w12_drain_checking(&mut session, &repo, &site, &mut adm);
  let err = session
    .checked()
    .unwrap()
    .unpacked
    .clone()
    .unwrap()
    .expect_err("must fail fsck");
  assert!(
    matches!(err.why, crate::receive::PackRefusal::Fsck { id, .. } if id == bad_early_id),
    "out-of-order 2-tree settle must still report earlier bad_early_id ({bad_early_id}), got {:?}",
    err.why
  );
}

/// R2 regression (Blocker 3): `RawPackReader::read_raw_bounded` must recompute its effective batch
/// cap AFTER `raw_pack_header` charges `Record` admission so a single chunk cannot inflate past
/// post-header `self.admission.left()`.
#[test]
fn w12_b1_r2_raw_pack_header_shrinks_cap_on_chunk_one() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat};
  use crate::unpack::{RawBatch, RawPackReader, RawStatus};

  let blob = vec![0u8; 12 * 1024];
  let mut compressed = Vec::new();
  {
    let mut enc = flate2::write::ZlibEncoder::new(&mut compressed, flate2::Compression::fast());
    std::io::Write::write_all(&mut enc, &blob).unwrap();
    enc.finish().unwrap();
  }
  let mut chunk = Vec::new();
  {
    let mut w = crate::pack::Writer::new(ObjectFormat::Sha1, 500, &mut chunk);
    let mut off = PACK_HEADER_LEN;
    for _ in 0..5 {
      let mut hdr = Vec::new();
      crate::entry::write(
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(blob.len()).unwrap(),
        },
        off,
        &mut hdr,
      )
      .unwrap();
      crate::out::Out::put(&mut w, &hdr);
      crate::out::Out::put(&mut w, &compressed);
      off += u64::try_from(hdr.len() + compressed.len()).unwrap();
    }
  }
  let mut raw = RawPackReader::new(ObjectFormat::Sha1, 80 * 1024, 0);
  let mut out = RawBatch::default();
  let step = raw
    .read_raw(&chunk, &mut out, 1 << 20)
    .expect("first 12 KiB blob fits post-header admission");
  assert_eq!(step.status, RawStatus::BatchFull);
  assert_eq!(
    out.entries.len(),
    1,
    "single-chunk pack with 500 declared records and 80 KiB admission must flush after 1 entry, got {}",
    out.entries.len()
  );
}

/// R2 regression (Blocker 2a): `DeltaTreeRootBytes::Raw` is already held in Shard 0's admission,
/// so `verify_delta_tree` must not charge `root_bytes.len()` a second time against
/// `worker_admission`.
#[test]
fn w12_b1_r2_verify_delta_tree_raw_root_not_double_charged() {
  use crate::object_name::{Kind, ObjectFormat, name_of};
  use crate::unpack::{DeltaNode, DeltaTreeRootBytes, DeltaTreeTask};

  let format = ObjectFormat::Sha1;
  let root_bytes = vec![b'a'; 64 * 1024];
  let target_bytes = vec![b'b'; 64 * 1024];
  let root_id = name_of(format, Kind::Blob, &root_bytes).unwrap();
  let target_id = name_of(format, Kind::Blob, &target_bytes).unwrap();
  let delta = build_insert_delta(root_bytes.len(), &target_bytes);
  let task = DeltaTreeTask {
    format,
    worker_admission: 80 * 1024,
    room: 1 << 20,
    root_at: Some(0),
    root_offset: Some(12),
    root_kind: Kind::Blob,
    root_id,
    root_depth: 0,
    root_bytes: DeltaTreeRootBytes::Raw(root_bytes),
    nodes: vec![DeltaNode {
      at: 1,
      offset: 128,
      stored: u64::try_from(delta.len()).unwrap(),
      crc: 0,
      delta,
      parent_in_tree: None,
    }],
    weight: 1,
  };
  let verified = crate::receive::verify_delta_tree(task);
  assert!(
    verified.first_error.is_none(),
    "Raw root must not be double-charged against worker_admission: {:?}",
    verified.first_error
  );
  assert_eq!(verified.items.len(), 1);
  let body = verified.items[0].outcome.as_ref().expect("verified target");
  assert_eq!(body.id, target_id);
}

struct MultiBaseOutside {
  bases: Vec<(crate::object_name::ObjectId, Vec<u8>)>,
}

impl crate::unpack::Outside for MultiBaseOutside {
  fn object(&self, id: &crate::object_name::ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self
      .bases
      .iter()
      .find(|(bid, _)| bid == id)
      .map(|(_, bytes)| (crate::object_name::Kind::Blob, bytes.as_slice()))
  }

  fn away(&self) -> Option<u64> {
    None
  }
}

/// R2 regression (Blocker 2c): `extract_outside_delta_forest` must budget external base waves so
/// multiple large external bases leave enough admission headroom for parallel worker target
/// reconstruction instead of greedily consuming all admission and causing spurious `PastAdmission`.
#[test]
fn w12_b1_r2_extract_outside_leaves_target_headroom_wave_by_wave() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, name_of};
  use crate::unpack::{DeltaTreeRootBytes, DeltaTreeTask, OutsideExtract};

  let format = ObjectFormat::Sha1;
  let size = 900 * 1024usize;
  let mut bases = Vec::new();
  let mut expected_ids = Vec::new();
  let mut pack = Vec::new();
  {
    let mut w = crate::pack::Writer::new(format, 4, &mut pack);
    let mut off = PACK_HEADER_LEN;
    for idx in 0..4u8 {
      let base_bytes = vec![b'A' + idx; size];
      let base_id = name_of(format, Kind::Blob, &base_bytes).unwrap();
      let mut target_bytes = base_bytes.clone();
      target_bytes[0] = b'z' - idx;
      expected_ids.push(name_of(format, Kind::Blob, &target_bytes).unwrap());
      let mut delta = Vec::new();
      crate::delta::write_sizes(
        crate::delta::Sizes {
          source: u64::try_from(size).unwrap(),
          target: u64::try_from(size).unwrap(),
        },
        &mut delta,
      );
      crate::delta::write_insert(&target_bytes[..1], &mut delta);
      crate::delta::write_copy(1, u64::try_from(size - 1).unwrap(), &mut delta).unwrap();
      let (_, next) = write_pack_entry(
        &mut w,
        off,
        Header {
          representation: Representation::RefDelta { base: base_id },
          size: u64::try_from(delta.len()).unwrap(),
        },
        &delta,
      );
      off = next;
      bases.push((base_id, base_bytes));
    }
    w.finish().unwrap();
  }
  let outside = MultiBaseOutside { bases };
  let (mut reader, mut pack_adm) = ingest_pack_into_raw_reader(&pack);
  let budget = 4 * 1024 * 1024u64;
  let mut adm = crate::Admission::new(budget);
  let mut stopped = crate::away::WaitOnce::default();
  let mut waves = 0usize;
  let mut verified_ids = Vec::new();
  loop {
    match reader
      .extract_outside_delta_forest(&outside, &mut adm, &mut stopped)
      .expect("thin-pack wave must not refuse valid external bases")
    {
      OutsideExtract::Trees(trees) => {
        waves += 1;
        for (tree, base_bytes, base_hold) in trees {
          let worker_admission = adm.left();
          let worker_hold = adm.hold(worker_admission).unwrap();
          let verified = crate::receive::verify_delta_tree(DeltaTreeTask {
            format,
            worker_admission,
            room: budget,
            root_at: tree.root_at,
            root_offset: tree.root_offset,
            root_kind: tree.root_kind,
            root_id: tree.root_id,
            root_depth: tree.root_depth,
            root_bytes: DeltaTreeRootBytes::Raw(base_bytes),
            nodes: tree.nodes,
            weight: tree.delta_bytes.max(1),
          });
          adm.release(worker_hold);
          assert!(
            verified.first_error.is_none(),
            "wave {waves} tree must have headroom for 900 KiB target: {:?}",
            verified.first_error
          );
          for item in verified.items {
            verified_ids.push(item.outcome.expect("target verified").id);
          }
          adm.release(base_hold);
          for h in tree.holds {
            pack_adm.release(h);
          }
        }
      }
      OutsideExtract::None => break,
      OutsideExtract::Away => panic!("unexpected Away"),
    }
  }
  assert_eq!(verified_ids, expected_ids);
  assert!(
    waves >= 2,
    "4 x 900 KiB external bases under 4 MiB must stream in >= 2 waves, got {waves}"
  );
  assert_eq!(adm.left(), budget, "all base holds must be released");
}

/// Builds a valid sorted Git `Kind::Tree` payload of `entry_count` entries (~39 B each) keyed by
/// `blob_id` and `tag`.
fn build_sorted_tree_bytes(
  entry_count: usize,
  blob_id: crate::object_name::ObjectId,
  tag: u8,
) -> Vec<u8> {
  let mut tree = Vec::with_capacity(entry_count * 40);
  for idx in 0..entry_count {
    let name = format!("f-{idx:05}-{tag:02}.txt");
    tree.extend_from_slice(b"100644 ");
    tree.extend_from_slice(name.as_bytes());
    tree.push(0);
    tree.extend_from_slice(blob_id.as_bytes());
  }
  tree
}

/// Builds a compact copy-plus-patch delta turning `source_len` bytes into `target_len` bytes
/// stamped with `tag` at byte 0 (`source_len > 0`, `target_len > 0`).
fn build_stamped_copy_delta(source_len: usize, target_len: usize, tag: u8) -> Vec<u8> {
  let mut delta = Vec::new();
  crate::delta::write_sizes(
    crate::delta::Sizes {
      source: crate::to_u64(source_len),
      target: crate::to_u64(target_len),
    },
    &mut delta,
  );
  crate::delta::write_insert(&[tag], &mut delta);
  let mut remaining = target_len - 1;
  while remaining > 0 {
    let chunk = remaining.min(source_len).min(0x00ff_ffff);
    crate::delta::write_copy(0, crate::to_u64(chunk), &mut delta).unwrap();
    remaining -= chunk;
  }
  delta
}

/// Computes the exact byte output of [`build_stamped_copy_delta`] independently as an oracle.
fn expected_stamped_copy_target(source: &[u8], target_len: usize, tag: u8) -> Vec<u8> {
  let mut out = Vec::with_capacity(target_len);
  out.push(tag);
  let mut remaining = target_len - 1;
  while remaining > 0 {
    let chunk = remaining.min(source.len()).min(0x00ff_ffff);
    out.extend_from_slice(&source[..chunk]);
    remaining -= chunk;
  }
  out
}

/// R3 Blocker 1 red-first regression: `verify_delta_tree` must cap optional non-`Blob` `Recent`
/// retention strictly to surplus headroom above `min_worker_admission`, so exact
/// `worker_admission == min_worker_admission` never fails with spurious `PastAdmission` on:
/// (a) a 2-node linear `Kind::Tree` chain (`100 KiB` Raw root -> `100 KiB` -> `100 KiB`), and
/// (b) a 2-leaf asymmetric `Kind::Tree` star (`100 KiB` + `400 KiB` leaves).
#[test]
fn w12_b1_r3_verify_delta_tree_non_blob_retain_never_starves_min_worker_admission() {
  use crate::object_name::{Kind, ObjectFormat, name_of};
  use crate::unpack::{DeltaNode, DeltaTreeRootBytes, DeltaTreeTask};

  let format = ObjectFormat::Sha1;
  let blob_id = name_of(format, Kind::Blob, b"r3-tree-leaf").unwrap();
  let root_tree = build_sorted_tree_bytes(2600, blob_id, 0);
  let tree_a = build_sorted_tree_bytes(2600, blob_id, 1);
  let tree_b = build_sorted_tree_bytes(2600, blob_id, 2);
  let tree_big = build_sorted_tree_bytes(10_400, blob_id, 3);
  assert!(root_tree.len() >= 100 * 1024 && tree_big.len() >= 400 * 1024);

  let root_id = name_of(format, Kind::Tree, &root_tree).unwrap();
  let a_id = name_of(format, Kind::Tree, &tree_a).unwrap();
  let b_id = name_of(format, Kind::Tree, &tree_b).unwrap();
  let big_id = name_of(format, Kind::Tree, &tree_big).unwrap();

  // (a) 2-node linear Kind::Tree chain at exact min_worker_admission.
  let d_root_a = build_insert_delta(root_tree.len(), &tree_a);
  let d_a_b = build_insert_delta(tree_a.len(), &tree_b);
  let chain_nodes = vec![
    DeltaNode {
      at: 1,
      offset: 100,
      stored: crate::to_u64(d_root_a.len()),
      crc: 0,
      delta: d_root_a,
      parent_in_tree: None,
    },
    DeltaNode {
      at: 2,
      offset: 200,
      stored: crate::to_u64(d_a_b.len()),
      crc: 0,
      delta: d_a_b,
      parent_in_tree: Some(0),
    },
  ];
  let chain_root = DeltaTreeRootBytes::Raw(root_tree.clone());
  let chain_min =
    crate::receive::VerifiedDeltaTree::min_worker_admission(&chain_nodes, &chain_root);
  let verified_chain = crate::receive::verify_delta_tree(DeltaTreeTask {
    format,
    worker_admission: chain_min,
    room: 1 << 20,
    root_at: Some(0),
    root_offset: Some(12),
    root_kind: Kind::Tree,
    root_id,
    root_depth: 0,
    root_bytes: chain_root,
    nodes: chain_nodes,
    weight: 1,
  });
  assert!(
    verified_chain.first_error.is_none(),
    "(a) 2-node Kind::Tree chain at exact min_worker_admission ({chain_min}) must succeed: {:?}",
    verified_chain.first_error
  );
  assert_eq!(verified_chain.items.len(), 2);
  let got_chain_ids: Vec<_> = verified_chain
    .items
    .iter()
    .map(|item| item.outcome.as_ref().expect("chain item").id)
    .collect();
  assert_eq!(got_chain_ids, vec![a_id, b_id]);

  // (b) 2-leaf asymmetric Kind::Tree star (100 KiB + 400 KiB) at exact min_worker_admission.
  let d_leaf_small = build_insert_delta(root_tree.len(), &tree_a);
  let d_leaf_big = build_insert_delta(root_tree.len(), &tree_big);
  let star_nodes = vec![
    DeltaNode {
      at: 1,
      offset: 100,
      stored: crate::to_u64(d_leaf_small.len()),
      crc: 0,
      delta: d_leaf_small,
      parent_in_tree: None,
    },
    DeltaNode {
      at: 2,
      offset: 200,
      stored: crate::to_u64(d_leaf_big.len()),
      crc: 0,
      delta: d_leaf_big,
      parent_in_tree: None,
    },
  ];
  let star_root = DeltaTreeRootBytes::Raw(root_tree);
  let star_min = crate::receive::VerifiedDeltaTree::min_worker_admission(&star_nodes, &star_root);
  let verified_star = crate::receive::verify_delta_tree(DeltaTreeTask {
    format,
    worker_admission: star_min,
    room: 1 << 20,
    root_at: Some(0),
    root_offset: Some(12),
    root_kind: Kind::Tree,
    root_id,
    root_depth: 0,
    root_bytes: star_root,
    nodes: star_nodes,
    weight: 1,
  });
  assert!(
    verified_star.first_error.is_none(),
    "(b) 2-leaf asymmetric Kind::Tree star at exact min_worker_admission ({star_min}) must succeed: {:?}",
    verified_star.first_error
  );
  assert_eq!(verified_star.items.len(), 2);
  let got_star_ids: Vec<_> = verified_star
    .items
    .iter()
    .map(|item| item.outcome.as_ref().expect("star item").id)
    .collect();
  assert_eq!(got_star_ids, vec![a_id, big_id]);
}

/// R3 Blocker 2 red-first regression: 5-node branching `Kind::Blob` tree (`peak_frames == 3`,
/// leaf target `100_000` B) at exact `worker_admission == min_worker_admission` must succeed
/// without geometric `DeltaDfsFrame` stack-capacity doubling over-charging past `min_worker_admission`.
#[test]
fn w12_b1_r3_verify_delta_tree_branching_stack_frames_match_min_worker_admission() {
  use crate::object_name::{Kind, ObjectFormat, name_of};
  use crate::unpack::{DeltaNode, DeltaTreeRootBytes, DeltaTreeTask};

  let format = ObjectFormat::Sha1;
  let root = vec![b'R'; 16 * 1024];
  let root_id = name_of(format, Kind::Blob, &root).unwrap();
  // Topology: R -> [A(0), B(1)], A -> [C(2), D(3)], C -> [E(4)] => peak_frames == 3.
  let a = expected_stamped_copy_target(&root, 100_000, b'A');
  let b = expected_stamped_copy_target(&root, 100_000, b'B');
  let c = expected_stamped_copy_target(&a, 100_000, b'C');
  let d = expected_stamped_copy_target(&a, 100_000, b'D');
  let e = expected_stamped_copy_target(&c, 100_000, b'E');
  let expected_ids: Vec<_> = [&a, &b, &c, &d, &e]
    .into_iter()
    .map(|bytes| name_of(format, Kind::Blob, bytes).unwrap())
    .collect();
  let deltas = [
    (None, build_stamped_copy_delta(root.len(), a.len(), b'A')),
    (None, build_stamped_copy_delta(root.len(), b.len(), b'B')),
    (Some(0), build_stamped_copy_delta(a.len(), c.len(), b'C')),
    (Some(0), build_stamped_copy_delta(a.len(), d.len(), b'D')),
    (Some(2), build_stamped_copy_delta(c.len(), e.len(), b'E')),
  ];
  let nodes: Vec<DeltaNode> = deltas
    .into_iter()
    .enumerate()
    .map(|(idx, (parent_in_tree, delta))| DeltaNode {
      at: idx + 1,
      offset: crate::to_u64((idx + 1) * 100),
      stored: crate::to_u64(delta.len()),
      crc: 0,
      delta,
      parent_in_tree,
    })
    .collect();
  let root_bytes = DeltaTreeRootBytes::Raw(root);
  let min_need = crate::receive::VerifiedDeltaTree::min_worker_admission(&nodes, &root_bytes);
  let verified = crate::receive::verify_delta_tree(DeltaTreeTask {
    format,
    worker_admission: min_need,
    room: 1 << 20,
    root_at: Some(0),
    root_offset: Some(12),
    root_kind: Kind::Blob,
    root_id,
    root_depth: 0,
    root_bytes,
    nodes,
    weight: 1,
  });
  assert!(
    verified.first_error.is_none(),
    "5-node branching tree (peak_frames == 3) at exact min_worker_admission ({min_need}) must succeed: {:?}",
    verified.first_error
  );
  assert_eq!(verified.items.len(), 5);
  let mut got: Vec<_> = verified
    .items
    .iter()
    .map(|item| (item.at, item.outcome.as_ref().expect("node ok").id))
    .collect();
  got.sort_by_key(|(at, _)| *at);
  let got_ids: Vec<_> = got.into_iter().map(|(_, id)| id).collect();
  assert_eq!(got_ids, expected_ids);
}

/// Runs `extract_outside_delta_forest` + `verify_delta_tree` wave by wave under `budget`,
/// returning `(wave_tree_counts, sorted_verified_ids)` and asserting zero errors and zero leaks.
fn drive_outside_waves_exact(
  pack: &[u8],
  outside: &MultiBaseOutside,
  budget: u64,
) -> (Vec<usize>, Vec<crate::object_name::ObjectId>) {
  use crate::object_name::ObjectFormat;
  use crate::unpack::{DeltaTreeRootBytes, DeltaTreeTask, OutsideExtract};

  let (mut reader, mut pack_adm) = ingest_pack_into_raw_reader(pack);
  let mut adm = crate::Admission::new(budget);
  let mut stopped = crate::away::WaitOnce::default();
  let mut wave_counts = Vec::new();
  let mut verified_pairs = Vec::new();
  loop {
    match reader
      .extract_outside_delta_forest(outside, &mut adm, &mut stopped)
      .expect("extract_outside_delta_forest must not fail")
    {
      OutsideExtract::Trees(trees) => {
        wave_counts.push(trees.len());
        for (tree, base_bytes, base_hold) in trees {
          let worker_admission = adm.left();
          let worker_hold = adm.hold(worker_admission).unwrap();
          let verified = crate::receive::verify_delta_tree(DeltaTreeTask {
            format: ObjectFormat::Sha1,
            worker_admission,
            room: budget,
            root_at: tree.root_at,
            root_offset: tree.root_offset,
            root_kind: tree.root_kind,
            root_id: tree.root_id,
            root_depth: tree.root_depth,
            root_bytes: DeltaTreeRootBytes::Raw(base_bytes),
            nodes: tree.nodes,
            weight: tree.delta_bytes.max(1),
          });
          adm.release(worker_hold);
          assert!(
            verified.first_error.is_none(),
            "wave {} verify_delta_tree failed under remaining admission {worker_admission}: {:?}",
            wave_counts.len(),
            verified.first_error
          );
          for item in verified.items {
            verified_pairs.push((item.at, item.outcome.expect("item ok").id));
          }
          adm.release(base_hold);
          for hold in tree.holds {
            pack_adm.release(hold);
          }
        }
      }
      OutsideExtract::None => break,
      OutsideExtract::Away => panic!("unexpected Away"),
    }
  }
  assert_eq!(adm.left(), budget, "zero base holds may be leaked");
  verified_pairs.sort_by_key(|(at, _)| *at);
  let ids = verified_pairs.into_iter().map(|(_, id)| id).collect();
  (wave_counts, ids)
}

/// Builds R3 Blocker 3 Counterexample (B): `B0` (`100_000` B) with a 6-node depth-3 branching
/// `OFS_DELTA` subtree (`400_000` B targets, true DFS peak `1_600_000` B) followed by `B1`
/// (`800_000` B -> `100_000` B target). When `dfs_sibling_late == true`, later siblings arrive
/// after the deep leaf so the tracker must propagate non-last-child demotions bottom-up.
fn build_branching_outside_counterexample_b(
  dfs_sibling_late: bool,
) -> (Vec<u8>, MultiBaseOutside, Vec<crate::object_name::ObjectId>) {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, name_of};

  let format = ObjectFormat::Sha1;
  let b0 = vec![b'0'; 100_000];
  let b1 = vec![b'1'; 800_000];
  let b0_id = name_of(format, Kind::Blob, &b0).unwrap();
  let b1_id = name_of(format, Kind::Blob, &b1).unwrap();

  // Tree under B0: n0(root child) -> [n1, n2], n1 -> [n3, n4], n3 -> [n5]; each 400_000 B.
  let n0 = expected_stamped_copy_target(&b0, 400_000, b'a');
  let n1 = expected_stamped_copy_target(&n0, 400_000, b'b');
  let n2 = expected_stamped_copy_target(&n0, 400_000, b'c');
  let n3 = expected_stamped_copy_target(&n1, 400_000, b'd');
  let n4 = expected_stamped_copy_target(&n1, 400_000, b'e');
  let n5 = expected_stamped_copy_target(&n3, 400_000, b'f');
  let t1 = expected_stamped_copy_target(&b1, 100_000, b'g');

  let d0 = build_stamped_copy_delta(b0.len(), n0.len(), b'a');
  let d1 = build_stamped_copy_delta(n0.len(), n1.len(), b'b');
  let d2 = build_stamped_copy_delta(n0.len(), n2.len(), b'c');
  let d3 = build_stamped_copy_delta(n1.len(), n3.len(), b'd');
  let d4 = build_stamped_copy_delta(n1.len(), n4.len(), b'e');
  let d5 = build_stamped_copy_delta(n3.len(), n5.len(), b'f');
  let dt1 = build_stamped_copy_delta(b1.len(), t1.len(), b'g');

  type BranchOrderEntry<'a> = (usize, Option<usize>, &'a [u8], &'a [u8]);
  // Order entries either BFS [n0, n1, n2, n3, n4, n5, t1] or late-sibling DFS [n0, n1, n3, n5, n4, n2, t1].
  let order: [BranchOrderEntry<'_>; 6] = if dfs_sibling_late {
    [
      (0, None, &d0, &n0),
      (1, Some(0), &d1, &n1),
      (3, Some(1), &d3, &n3),
      (5, Some(3), &d5, &n5),
      (4, Some(1), &d4, &n4),
      (2, Some(0), &d2, &n2),
    ]
  } else {
    [
      (0, None, &d0, &n0),
      (1, Some(0), &d1, &n1),
      (2, Some(0), &d2, &n2),
      (3, Some(1), &d3, &n3),
      (4, Some(1), &d4, &n4),
      (5, Some(3), &d5, &n5),
    ]
  };
  let mut pack = Vec::new();
  let mut expected_ids = Vec::new();
  let mut offsets = [0u64; 6];
  {
    let mut w = crate::pack::Writer::new(format, 7, &mut pack);
    let mut off = PACK_HEADER_LEN;
    for (node_id, parent_node, delta, target) in order {
      let repr = match parent_node {
        None => Representation::RefDelta { base: b0_id },
        Some(p) => Representation::OfsDelta { base: offsets[p] },
      };
      let (entry_off, next) = write_pack_entry(
        &mut w,
        off,
        Header {
          representation: repr,
          size: crate::to_u64(delta.len()),
        },
        delta,
      );
      offsets[node_id] = entry_off;
      off = next;
      expected_ids.push(name_of(format, Kind::Blob, target).unwrap());
    }
    let _ = write_pack_entry(
      &mut w,
      off,
      Header {
        representation: Representation::RefDelta { base: b1_id },
        size: crate::to_u64(dt1.len()),
      },
      &dt1,
    );
    expected_ids.push(name_of(format, Kind::Blob, &t1).unwrap());
    w.finish().unwrap();
  }
  let outside = MultiBaseOutside {
    bases: vec![(b0_id, b0), (b1_id, b1)],
  };
  (pack, outside, expected_ids)
}

/// R3 Blocker 3 red-first regression: `OutsideForest` wave budgeting must account for exact
/// structural/stack admission and multi-level branching DFS peaks matching
/// `VerifiedDeltaTree::min_worker_admission` 1:1 while preserving single-large-base progress.
#[test]
fn w12_b1_r3_extract_outside_exact_structural_and_branching_dfs_wave_budget() {
  use crate::entry::{Header, PACK_HEADER_LEN, Representation};
  use crate::object_name::{Kind, ObjectFormat, name_of};

  let format = ObjectFormat::Sha1;

  // Counterexample (A): flat 2-base structural boundary (budget = 2_000_000, B0/B1 = 500_000 -> 1_000_000).
  let b0 = vec![b'A'; 500_000];
  let b1 = vec![b'B'; 500_000];
  let b0_id = name_of(format, Kind::Blob, &b0).unwrap();
  let b1_id = name_of(format, Kind::Blob, &b1).unwrap();
  let t0 = expected_stamped_copy_target(&b0, 1_000_000, b'x');
  let t1 = expected_stamped_copy_target(&b1, 1_000_000, b'y');
  let d0 = build_stamped_copy_delta(b0.len(), t0.len(), b'x');
  let d1 = build_stamped_copy_delta(b1.len(), t1.len(), b'y');
  let mut pack_a = Vec::new();
  {
    let mut w = crate::pack::Writer::new(format, 2, &mut pack_a);
    let (_, next) = write_pack_entry(
      &mut w,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::RefDelta { base: b0_id },
        size: crate::to_u64(d0.len()),
      },
      &d0,
    );
    let _ = write_pack_entry(
      &mut w,
      next,
      Header {
        representation: Representation::RefDelta { base: b1_id },
        size: crate::to_u64(d1.len()),
      },
      &d1,
    );
    w.finish().unwrap();
  }
  let outside_a = MultiBaseOutside {
    bases: vec![(b0_id, b0), (b1_id, b1)],
  };
  let (waves_a, ids_a) = drive_outside_waves_exact(&pack_a, &outside_a, 2_000_000);
  assert_eq!(
    waves_a,
    vec![1, 1],
    "(A) structural boundary must split B0 and B1 across 2 waves, got {waves_a:?}"
  );
  assert_eq!(
    ids_a,
    vec![
      name_of(format, Kind::Blob, &t0).unwrap(),
      name_of(format, Kind::Blob, &t1).unwrap(),
    ]
  );

  // Counterexample (B): branching depth-3 OFS_DELTA subtree (both BFS and late-sibling DFS orders).
  for dfs_sibling_late in [false, true] {
    let (pack_b, outside_b, expected_b) =
      build_branching_outside_counterexample_b(dfs_sibling_late);
    let (waves_b, ids_b) = drive_outside_waves_exact(&pack_b, &outside_b, 2_000_000);
    assert_eq!(
      waves_b,
      vec![1, 1],
      "(B, late_sibling={dfs_sibling_late}) wave 1 must take only B0 so 1.6 MB DFS peak fits, got {waves_b:?}"
    );
    assert_eq!(ids_b, expected_b);
  }

  // (C) Single-large-base progress: 2.5 MiB base + 1 MiB target under 4 MiB budget -> 1 wave.
  let big_base = vec![b'L'; 2_621_440];
  let big_base_id = name_of(format, Kind::Blob, &big_base).unwrap();
  let big_target = expected_stamped_copy_target(&big_base, 1_048_576, b'Z');
  let big_delta = build_stamped_copy_delta(big_base.len(), big_target.len(), b'Z');
  let mut pack_c = Vec::new();
  {
    let mut w = crate::pack::Writer::new(format, 1, &mut pack_c);
    let _ = write_pack_entry(
      &mut w,
      PACK_HEADER_LEN,
      Header {
        representation: Representation::RefDelta { base: big_base_id },
        size: crate::to_u64(big_delta.len()),
      },
      &big_delta,
    );
    w.finish().unwrap();
  }
  let outside_c = MultiBaseOutside {
    bases: vec![(big_base_id, big_base)],
  };
  let (waves_c, ids_c) = drive_outside_waves_exact(&pack_c, &outside_c, 4 * 1024 * 1024);
  assert_eq!(
    waves_c,
    vec![1],
    "(C) single large base must progress in 1 wave"
  );
  assert_eq!(
    ids_c,
    vec![name_of(format, Kind::Blob, &big_target).unwrap()]
  );
}

/// R4 Blocker 1 (`slates-git` unit): `RawPackReader::detach_inflater_cache` stops `Inflater::drop`
/// from pushing its ~64 KiB `Decompress` into the dropping thread's `KEPT_INFLATERS` TLS vec,
/// while an attached reader returns its state for O(1) reuse.
#[test]
fn w12_b1_r4_b1_raw_pack_reader_detach_inflater_cache_prevents_tls_accumulation() {
  use crate::object_name::ObjectFormat;
  use crate::store::deflaters;
  use crate::unpack::RawPackReader;

  let _ = deflaters::let_go();
  assert_eq!(deflaters::kept_inflaters(), 0);
  {
    let mut detached = RawPackReader::new(ObjectFormat::Sha1, 4096, 0);
    detached.detach_inflater_cache();
  }
  assert_eq!(
    deflaters::kept_inflaters(),
    0,
    "detached RawPackReader must free inflater without pushing into TLS"
  );
  {
    let _attached = RawPackReader::new(ObjectFormat::Sha1, 4096, 0);
  }
  assert_eq!(
    deflaters::kept_inflaters(),
    1,
    "attached RawPackReader must retain exactly 1 inflater for O(1) reuse"
  );
  {
    let _reused = RawPackReader::new(ObjectFormat::Sha1, 4096, 0);
  }
  assert_eq!(
    deflaters::kept_inflaters(),
    1,
    "reused attached RawPackReader must keep TLS cache bounded at 1"
  );
  let _ = deflaters::let_go();
}

/// R4 Blocker 2 (`slates-git` unit): `VerifiedDeltaTree::total_work_bytes` sums the root
/// uncompressed length plus every delta target size for both `Raw` and `Compressed` roots.
#[test]
fn w12_b1_r4_b2_total_work_bytes_accounts_for_root_and_every_delta_target() {
  use crate::unpack::{DeltaNode, DeltaTreeRootBytes};

  let mut d1 = Vec::new();
  crate::delta::write_sizes(
    crate::delta::Sizes {
      source: 10_000,
      target: 12_000,
    },
    &mut d1,
  );
  let mut d2 = Vec::new();
  crate::delta::write_sizes(
    crate::delta::Sizes {
      source: 12_000,
      target: 15_000,
    },
    &mut d2,
  );
  let nodes = vec![
    DeltaNode {
      at: 1,
      offset: 20,
      stored: 8,
      crc: 0,
      delta: d1,
      parent_in_tree: None,
    },
    DeltaNode {
      at: 2,
      offset: 40,
      stored: 8,
      crc: 0,
      delta: d2,
      parent_in_tree: Some(0),
    },
  ];
  let raw_root = DeltaTreeRootBytes::Raw(vec![0u8; 10_000]);
  let comp_root = DeltaTreeRootBytes::Compressed {
    zlib: vec![0u8; 64],
    size: 10_000,
  };
  assert_eq!(
    crate::receive::VerifiedDeltaTree::total_work_bytes(&nodes, &raw_root),
    37_000
  );
  assert_eq!(
    crate::receive::VerifiedDeltaTree::total_work_bytes(&nodes, &comp_root),
    37_000
  );
}

/// Builds a push request whose single tree contains 128 entries so settling populates `TreeEdgeSet`.
fn build_tree_edge_invalidation_request(format: crate::object_name::ObjectFormat) -> Vec<u8> {
  use crate::object_name::{Kind, ObjectId, name_of};

  let blob = b"r4-b3-session-blob\n";
  let blob_id = name_of(format, Kind::Blob, blob).unwrap();
  let mut tree_bytes = Vec::new();
  for idx in 0..128u32 {
    tree_bytes.extend_from_slice(format!("100644 f-{idx:03}.txt\0").as_bytes());
    tree_bytes.extend_from_slice(blob_id.as_bytes());
  }
  let tree_id = name_of(format, Kind::Tree, &tree_bytes).unwrap();
  let commit_bytes = format!(
    "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nmsg\n"
  )
  .into_bytes();
  let commit_id = name_of(format, Kind::Commit, &commit_bytes).unwrap();
  let (pack, _) = crate::pack::of_whole_placed(
    format,
    [
      (Kind::Blob, &blob[..]),
      (Kind::Tree, &tree_bytes[..]),
      (Kind::Commit, &commit_bytes[..]),
    ]
    .into_iter(),
  )
  .unwrap();
  w12_request_with_pack(
    &[(ObjectId::null(format), commit_id, b"refs/heads/main")],
    &pack,
  )
}

/// R4 Blocker 3 (`slates-git` unit): `Session::invalidate_tree_edges` immediately releases all
/// admission holds held by `TreeEdgeSet`, suppresses further `merge_chunk` charges, and leaves
/// connectivity verification passing via exact per-tree checking.
#[test]
fn w12_b1_r4_b3_session_invalidate_tree_edges_releases_admission_and_falls_back_cleanly() {
  use crate::object_name::ObjectFormat;

  let format = ObjectFormat::Sha1;
  let req = build_tree_edge_invalidation_request(format);
  let advertised = crate::receive::Advertised {
    format,
    atomic: false,
    ofs_delta: true,
    push_options: false,
    session_id: None,
    agent: b"slates/test",
  };
  let mut admission = crate::Admission::new(1 << 20);
  let repo = Repo::default();
  let mut site = MetaCountingSite::new(&repo);
  let mut session = Session::new(&advertised, &HIDDEN);
  let mut batch = crate::unpack::DeferredBatch::default();
  let got = session
    .input_deferred(&req, &mut site, &mut admission, &mut batch)
    .expect("input_deferred");
  assert!(
    matches!(got, crate::receive::DeferredInput::PackEnded(Ok(()))),
    "expected PackEnded(Ok(())) on complete pack, got {got:?}"
  );
  let mut deferred_error = None;
  flush_group_batch(
    &mut session,
    &mut site,
    &mut admission,
    &mut batch,
    &mut deferred_error,
  );
  assert!(deferred_error.is_none());
  let (before_total, before_table) = session.tree_edges_retained_bytes();
  assert!(
    before_total > 0 && before_table > 0,
    "precondition: settling a tree must charge TreeEdgeSet (total={before_total}, table={before_table})"
  );
  let left_before = admission.left();
  session.invalidate_tree_edges(&mut admission);
  assert_eq!(session.tree_edges_retained_bytes(), (0, 0));
  assert_eq!(
    admission.left(),
    left_before + before_total,
    "invalidate_tree_edges must return every retained TreeEdgeSet byte to admission"
  );
  let finished = session
    .finish_deferred(Ok(()), &mut site, &mut admission)
    .expect("finish_deferred");
  assert!(finished);
  finish_group_resolve_and_check(&mut session, &mut site, &repo, &mut admission, &mut batch);
  assert!(session.checked().is_some());
}

/// Populates `TreeEdgeSet` on a fresh `Session` by feeding `req` in two pieces and settling all
/// deferred entries, returning `(session, admission, te_total)`.
fn seed_session_with_tree_edges(
  req: &[u8],
) -> (
  Session<'static, &'static super::HideRefs>,
  crate::Admission,
  u64,
) {
  use crate::object_name::ObjectFormat;

  let advertised = crate::receive::Advertised {
    format: ObjectFormat::Sha1,
    atomic: false,
    ofs_delta: true,
    push_options: false,
    session_id: None,
    agent: b"slates/test",
  };
  let mut admission = crate::Admission::new(1 << 20);
  let repo = Repo::default();
  let mut site = MetaCountingSite::new(&repo);
  let mut session = Session::new(&advertised, &HIDDEN);
  let mut batch = crate::unpack::DeferredBatch::default();
  let req_end = req.windows(4).position(|w| w == b"PACK").unwrap();
  let split = req_end + 12;
  let step1 = session
    .input_deferred(&req[..split], &mut site, &mut admission, &mut batch)
    .expect("input_deferred header");
  assert!(matches!(step1, crate::receive::DeferredInput::More));
  let step2 = session
    .input_deferred(&req[split..], &mut site, &mut admission, &mut batch)
    .expect("input_deferred pack");
  assert!(matches!(
    step2,
    crate::receive::DeferredInput::PackEnded(Ok(()))
  ));
  let mut deferred_error = None;
  flush_group_batch(
    &mut session,
    &mut site,
    &mut admission,
    &mut batch,
    &mut deferred_error,
  );
  assert!(deferred_error.is_none());
  let (te_total, _) = session.tree_edges_retained_bytes();
  (session, admission, te_total)
}

/// R5 Blocker 2 (`slates-git` red-first): `Session::note_pack_bytes` must invalidate optional
/// `TreeEdgeSet` holds BEFORE `admission.charge(bytes)` fails so arriving pack chunks never abort
/// valid pushes with spurious `PastAdmission` while `TreeEdgeSet` holds reclaimable credit.
#[test]
fn w12_b1_r5_b2_note_pack_bytes_invalidates_tree_edges_before_past_admission() {
  use crate::object_name::ObjectFormat;

  let req = build_tree_edge_invalidation_request(ObjectFormat::Sha1);
  let (mut session, mut admission, te_total) = seed_session_with_tree_edges(&req);
  assert!(te_total > 0 && session.has_tree_edges());
  let chunk_len = usize::try_from(te_total).unwrap();
  let pin = admission
    .hold(admission.left().saturating_sub(te_total / 2))
    .expect("pin admission");
  assert!(admission.left() < te_total);
  let res = session.note_pack_bytes(chunk_len, &mut admission);
  admission.release(pin);
  assert!(
    res.is_ok(),
    "note_pack_bytes must invalidate TreeEdgeSet before failing PastAdmission, got {res:?}"
  );
  assert_eq!(session.tree_edges_retained_bytes(), (0, 0));
  assert!(!session.has_tree_edges() && !session.is_done());
}

/// R5 Polish P3 (`slates-git` red-first): `VerifiedDeltaTree::total_work_bytes` must enforce a
/// per-node structural floor (`size_of::<VerifiedDeltaItem>()`) so 2,700 zero-byte-target delta
/// stars report non-trivial work and offload to `DeltaForestPool` instead of running inline.
#[test]
fn w12_b1_r5_p3_total_work_bytes_enforces_per_node_structural_floor() {
  use crate::unpack::{DeltaNode, DeltaTreeRootBytes};

  let mut zero_delta = Vec::new();
  crate::delta::write_sizes(
    crate::delta::Sizes {
      source: 16_384,
      target: 0,
    },
    &mut zero_delta,
  );
  assert_eq!(
    crate::delta::sizes(&zero_delta)
      .expect("valid 4-byte zero-target delta")
      .0,
    crate::delta::Sizes {
      source: 16_384,
      target: 0,
    }
  );
  let node_count = 2_700usize;
  let nodes: Vec<DeltaNode> = (0..node_count)
    .map(|idx| DeltaNode {
      at: idx + 1,
      offset: u64::try_from((idx + 1) * 16).unwrap(),
      stored: u64::try_from(zero_delta.len()).unwrap(),
      crc: 0,
      delta: zero_delta.clone(),
      parent_in_tree: None,
    })
    .collect();
  let root = DeltaTreeRootBytes::Raw(vec![0u8; 16_384]);
  let work = crate::receive::VerifiedDeltaTree::total_work_bytes(&nodes, &root);
  let floor = u64::try_from(node_count).unwrap().saturating_mul(
    u64::try_from(core::mem::size_of::<crate::receive::VerifiedDeltaItem>()).unwrap(),
  );
  assert!(
    work >= floor,
    "2,700 zero-byte-target delta star must report >= structural floor {floor}, got {work}"
  );
}
