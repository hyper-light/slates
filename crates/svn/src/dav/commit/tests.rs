//! HTTPv2 commits (A-681 part C): the requests ra_serf 1.15 sends for a commit, driven through the commit drive over an
//! empty repository, the work landed by the commit step.

use std::collections::BTreeMap;

use super::*;
use crate::commit::revision::Revision as RevisionToCommit;
use crate::dump::Uuid;
use crate::lock::{AprTime, CommitLocks};
use crate::migration::{Repository, Room};

/// Shape: room enough for every body these tests send.
const ROOM: usize = 1 << 20;
/// Shape: the XML reader's bounds for a PROPPATCH body.
const BOUNDS: Bounds = Bounds {
  body_bytes: ROOM,
  depth: 16,
  name_bytes: 256,
  attributes: 1 << 12,
  elements: 1 << 12,
};
/// Shape: the test repository's UUID.
const UUID: &[u8] = b"00000000-0000-4000-8000-000000000681";
/// Shape: the instant the repository was made at.
const CREATED: &[u8] = b"2026-11-20T00:00:00.000000Z";
/// Shape: the owner's instant the commit is judged and stamped at.
const NOW: AprTime = AprTime(1_795_100_000_000_000);
/// Shape: the POST body ra_serf 1.15 sends for `svn commit -m first` (`create_txn_post_body`).
const POST: &[u8] = b"(create-txn-with-props (7 svn:log 5 first 10 svn:author 3 eve))";
/// Shape: an svndiff (version 0) making `hello\n` from nothing: one window, one new-data instruction.
const HELLO_DELTA: &[u8] = b"SVN\x00\x00\x00\x06\x01\x06\x86hello\n";
/// Shape: a PROPPATCH setting `svn:eol-style` and a custom property in base64, as ra_serf writes it.
const PROPPATCH: &[u8] = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:V=\"http://subversion.tigris.org/xmlns/dav/\" \
xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:eol-style>native</S:eol-style>\
<C:colour V:encoding=\"base64\">Ymx1ZQ==</C:colour></D:prop></D:set></D:propertyupdate>";

/// An empty repository: revision 0, its root alone.
fn empty() -> Repository {
  let room = Room {
    entries: ROOM,
    bytes: 1 << 30,
  };
  Repository::new(Uuid::parse(UUID).unwrap(), CREATED, room).unwrap()
}

/// A transaction's setup over `repository`, alice committing, its revision properties from [`POST`].
fn setup(repository: &Repository) -> Setup {
  let _ = repository;
  Setup {
    base_path: String::from("/"),
    repository_url: String::from("http://svn.example/repo"),
    filesystem: String::from("repo"),
    transaction: String::from("0-1"),
    locks: CommitLocks {
      user: Some(String::from("alice")),
      presented: BTreeMap::new(),
      keep: false,
    },
    now: NOW,
    room: ROOM,
    rules: None,
    revision_properties: transaction_properties(POST, Some("alice")).unwrap(),
  }
}

/// Every hook due passed.
fn passed(_: &Due) -> Result<(), Vec<(u32, String)>> {
  Ok(())
}

/// A-681 (`create_txn.c`, `skel.c`): do read the POST's skel in its explicit-length form, its implicit form and the
/// bare `( create-txn )`, and a malformed one; expect `svn:log` kept, the client's `svn:author` replaced by the
/// principal's, nothing from the bare form but the author, and the malformed one refused.
#[test]
fn a_posts_skel_names_the_revision_properties_the_principal_authors() {
  let alice = |body: &[u8]| transaction_properties(body, Some("alice"));
  let expected = vec![
    (b"svn:author".to_vec(), b"alice".to_vec()),
    (b"svn:log".to_vec(), b"first".to_vec()),
  ];
  assert_eq!(
    (
      alice(POST),
      alice(b"( create-txn-with-props ( svn:log first ) )"),
      alice(b"( create-txn )"),
      alice(b"( create-txn-with-props ( svn:log ) )").is_err(),
      alice(b"(create-txn").is_err(),
    ),
    (
      Ok(expected.clone()),
      Ok(expected),
      Ok(vec![(b"svn:author".to_vec(), b"alice".to_vec())]),
      true,
      true,
    )
  );
}

/// A-681 (`commit.c` as ra_serf drives it; `repos.c` and `mod_dav.c`'s methods): do begin a transaction over an empty
/// repository, MKCOL `/trunk`, PUT `/trunk/a.txt`'s text as an added file, PROPPATCH two of its properties, MERGE, and
/// land the accepted work with the commit step. Expect `201`, `201`, `207` naming both properties, the work accepted,
/// and revision 1 committed holding the directory and the file, the file's text `hello\n`, its log alice's message.
#[test]
fn a_commit_over_http_adds_a_directory_and_a_file_and_lands_as_revision_one() {
  let mut repository = empty();
  let hooks: Hooks<'_> = &passed;
  let world = World {
    index: repository.index(),
    green: &repository,
    locks: repository.locks(),
  };
  let mut commit = DavCommit::begin(
    setup(&repository),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let made = commit.mkcol(&world, hooks, "/trunk").status;
  let put = Put {
    body: HELLO_DELTA,
    base_md5: None,
    result_md5: Some("b1946ac92492d2347c6235b4d2611184"),
    version_name: None,
  };
  let written = commit.put(&world, hooks, "/trunk/a.txt", &put).status;
  let patched = commit.proppatch(&world, hooks, ("/trunk/a.txt", None), (PROPPATCH, &BOUNDS));
  let patched_text = String::from_utf8_lossy(&patched.body).into_owned();
  let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
    panic!("the MERGE was refused");
  };
  let paths: Vec<String> = work
    .record
    .changes
    .iter()
    .map(|row| row.path.clone())
    .collect();
  let texts: Vec<Vec<u8>> = work
    .texts
    .iter()
    .filter_map(|identity| sink.sealed(identity).map(|bytes| bytes.into_owned()))
    .collect();
  let log = work
    .revision_properties
    .iter()
    .find(|(name, _)| name.as_slice() == b"svn:log")
    .map(|(_, value)| value.clone());
  let committed = repository.commit(RevisionToCommit::of_work(*work, NOW).unwrap());
  assert_eq!(
    (
      made,
      written,
      patched.status,
      patched_text.contains("<ns1:eol-style/>") && patched_text.contains("<ns2:colour/>"),
      paths,
      texts,
      log,
      committed,
      commit.over(),
    ),
    (
      201,
      201,
      207,
      true,
      vec![String::from("/trunk"), String::from("/trunk/a.txt")],
      vec![b"hello\n".to_vec()],
      Some(b"first".to_vec()),
      Ok(1),
      true,
    )
  );
}

/// A-681 (`dav_svn__convert_err`; the early-error rule): do PUT a file as opened at revision 0 where none exists, then
/// MKCOL in the same transaction; expect the first refused `404` with FSFS's "File not found" (160013) in `D:error`,
/// and the second `404` "No such transaction", the transaction over.
#[test]
fn a_refused_request_ends_its_transaction() {
  let repository = empty();
  let hooks: Hooks<'_> = &passed;
  let world = World {
    index: repository.index(),
    green: &repository,
    locks: repository.locks(),
  };
  let mut commit = DavCommit::begin(
    setup(&repository),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let put = Put {
    body: HELLO_DELTA,
    base_md5: None,
    result_md5: None,
    version_name: Some(0),
  };
  let refused = commit.put(&world, hooks, "/missing.txt", &put);
  let after = commit.mkcol(&world, hooks, "/trunk");
  let words = |answer: &HttpAnswer| String::from_utf8_lossy(&answer.body).into_owned();
  assert_eq!(
    (
      refused.status,
      words(&refused).contains("errcode=\"160013\""),
      after.status,
      words(&after).contains("No such transaction '0-1'"),
      commit.over(),
    ),
    (404, true, 404, true, true)
  );
}

/// A-681 & Round-18 `R17-W2` (RFC 4918 §10.4; `libsvn_ra_serf/commit.c` `setup_put_headers` /
/// `setup_delete_headers`): Do parse no-tag lists, multi-resource tagged lists, multiple lists
/// under one resource tag, negated `(Not <opaquelocktoken:...>)` conditions, entity tags containing
/// `<opaquelocktoken:fake>` and escaped quotes, and malformed headers. Expect: every non-negated
/// lock token is paired with its exact `<Resource-Tag>` (or `None` for no-tag lists), negated
/// tokens and entity tags are ignored, and malformed headers return `Err(MalformedIfHeader)`.
#[test]
fn round18_r17_w2_if_lock_tokens_preserves_resource_tags_and_validates_rfc4918_grammar() {
  fn tok<'a>(resource: Option<&'a str>, token: &'a str) -> PresentedIfToken<'a> {
    PresentedIfToken { resource, token }
  }

  assert_eq!(
    DavCommit::if_lock_tokens("(<opaquelocktoken:6b4a5e2c-0000>)"),
    Ok(vec![tok(None, "opaquelocktoken:6b4a5e2c-0000")])
  );
  assert_eq!(
    DavCommit::if_lock_tokens(
      "<http://svn.example/repo/a> (<opaquelocktoken:one>) (Not <opaquelocktoken:two>) \
       <http://svn.example/repo/b> (<opaquelocktoken:three>)"
    ),
    Ok(vec![
      tok(Some("http://svn.example/repo/a"), "opaquelocktoken:one"),
      tok(Some("http://svn.example/repo/b"), "opaquelocktoken:three"),
    ])
  );
  // Multiple lists under one resource tag share that resource tag.
  assert_eq!(
    DavCommit::if_lock_tokens(
      "</repo/trunk/sub/a.txt> (<opaquelocktoken:t1>) (<opaquelocktoken:t2>)"
    ),
    Ok(vec![
      tok(Some("/repo/trunk/sub/a.txt"), "opaquelocktoken:t1"),
      tok(Some("/repo/trunk/sub/a.txt"), "opaquelocktoken:t2"),
    ])
  );
  // Entity tags (including `<opaquelocktoken:...>` and trailing literal `\` per RFC 9110 §8.8.3)
  // are skipped without backslash escaping (`A-947` Round 20 `R19-N1`).
  assert_eq!(DavCommit::if_lock_tokens("([\"etag\"])"), Ok(Vec::new()));
  assert_eq!(
    DavCommit::if_lock_tokens(
      "([W/\"x<opaquelocktoken:fake>]\"] [\"foo\\\"] Not <opaquelocktoken:neg> <opaquelocktoken:real>)"
    ),
    Ok(vec![tok(None, "opaquelocktoken:real")])
  );
  assert_eq!(DavCommit::if_lock_tokens("   "), Ok(Vec::new()));

  let malformed = [
    "<http://svn.example/repo/a>",
    "(<opaquelocktoken:1>) <http://svn.example/repo/a> (<opaquelocktoken:2>)",
    "()",
    "(<opaquelocktoken:1>",
    "(Not )",
    "(Not Not <opaquelocktoken:1>)",
    "(Nothing)",
    "garbage",
    "<> (<opaquelocktoken:1>)",
    "([\"unclosed)",
    "<http://svn.example/repo/a> (<bad token>)",
  ];
  for bad in malformed {
    assert_eq!(
      DavCommit::if_lock_tokens(bad),
      Err(MalformedIfHeader),
      "malformed If header must fail: {bad:?}"
    );
  }
}

/// A-681 (§4.17.1 "A push's intake": a body is taken as it arrives, never held whole). Do: begin a PUT of a new file
/// and hand its svndiff to the drive a byte at a time, end it, and MERGE. Expect `201`, and the accepted work holding
/// the file's text `hello\n`, as the PUT taken whole makes it.
#[test]
fn a_puts_body_taken_a_byte_at_a_time_makes_the_text_it_makes_whole() {
  let repository = empty();
  let hooks: Hooks<'_> = &passed;
  let world = World {
    index: repository.index(),
    green: &repository,
    locks: repository.locks(),
  };
  let mut commit = DavCommit::begin(
    setup(&repository),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let start = PutStart {
    base_md5: None,
    result_md5: Some("b1946ac92492d2347c6235b4d2611184"),
    version_name: None,
  };
  let put_id = commit.begin_put(&world, hooks, "/a.txt", &start).unwrap();
  let taken = HELLO_DELTA.iter().all(|byte| {
    commit
      .put_chunk(&world, hooks, put_id, std::slice::from_ref(byte))
      .is_ok()
  });
  let ended = commit.end_put(&world, hooks, put_id).status;
  let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
    panic!("the MERGE was refused");
  };
  let texts: Vec<Vec<u8>> = work
    .texts
    .iter()
    .filter_map(|identity| sink.sealed(identity).map(|bytes| bytes.into_owned()))
    .collect();
  assert_eq!(
    (taken, ended, texts),
    (true, 201, vec![b"hello\n".to_vec()])
  );
}

/// Seeds a repository with `/pub/ok.txt`, `/pub/secret/vault.txt`, and `/trunk/ok.txt` at r1.
fn seeded_secret_repo() -> Repository {
  let mut repo = empty();
  let hooks: Hooks<'_> = &passed;
  let (work, sink) = {
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup(&repo),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(commit.mkcol(&world, hooks, "/pub").status, 201);
    assert_eq!(commit.mkcol(&world, hooks, "/pub/secret").status, 201);
    assert_eq!(commit.mkcol(&world, hooks, "/trunk").status, 201);
    let put = Put {
      body: HELLO_DELTA,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    assert_eq!(commit.put(&world, hooks, "/pub/ok.txt", &put).status, 201);
    assert_eq!(
      commit
        .put(&world, hooks, "/pub/secret/vault.txt", &put)
        .status,
      201
    );
    assert_eq!(commit.put(&world, hooks, "/trunk/ok.txt", &put).status, 201);
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("seed MERGE failed");
    };
    (work, sink)
  };
  let mut revision = RevisionToCommit::of_work(*work, NOW).unwrap();
  for id in revision
    .record
    .changes
    .iter()
    .filter_map(|c| c.text.map(|t| t.identity))
  {
    if let Some(bytes) = sink.sealed(&id) {
      revision.contents.insert(id, bytes.into_owned());
    }
  }
  repo.commit(revision).unwrap();
  repo
}

/// Builds `CommitRules::Policy` with `Allow Read /`, `Deny Read /pub/secret`, and
/// `Allow Submit /trunk`.
fn bob_commit_rules() -> crate::commit::drive::CommitRules {
  use crate::authz::{PolicySegment, PrincipalRules, ReadPathRule};
  let lit = |s: &str| PolicySegment::Literal(s.as_bytes().into());
  crate::commit::drive::CommitRules::Policy {
    read: PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("pub"), lit("secret")],
          allow: false,
        },
      ],
    ),
    submit: PrincipalRules::from_read_rules(
      false,
      &[ReadPathRule {
        segments: vec![lit("trunk")],
        allow: true,
      }],
    ),
    rewrite: PrincipalRules::deny_all(),
    delete: PrincipalRules::from_delete_rules(&[]),
  }
}

/// Round-11 Item 3 (`R10-B3`, `DavCommit` mid-edit authz for `COPY` and `PUT`): Do begin a
/// `DavCommit` with `CommitRules::Policy` (`Allow Read /`, `Deny Read /pub/secret`,
/// `Allow Submit /trunk`), then attempt (1) `COPY /pub -> /trunk/exfil`, (2) `COPY
/// /pub/secret/vault.txt -> /trunk/v.txt`, (3) `PUT /pub/secret/vault.txt`, and (4) legitimate
/// `COPY /pub/ok.txt -> /trunk/copy.txt` + `PUT /trunk/new.txt`. Expect: (1)–(3) are refused `403`
/// (`220001` / `220004`) with zero `actual:` MD5 bytes leaked, and (4) succeeds (`201`).
#[test]
fn round11_item3_dav_commit_refuses_denied_copy_and_put_while_allowing_trunk() {
  let repo = seeded_secret_repo();
  let hooks: Hooks<'_> = &passed;
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let begin_bob = || {
    let mut s = setup(&repo);
    s.rules = Some(bob_commit_rules());
    DavCommit::begin(
      s,
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap()
  };

  // 1. Recursive COPY of /pub (containing denied /pub/secret) -> 403 / 220001
  let mut c1 = begin_bob();
  let ans1 = c1.copy(&world, hooks, ("/pub", 1), "/trunk/exfil");
  let body1 = String::from_utf8_lossy(&ans1.body);
  assert_eq!(ans1.status, 403, "COPY /pub must refuse 403: {body1}");
  assert!(body1.contains("220001"), "expected E220001: {body1}");

  // 2. Direct COPY of denied /pub/secret/vault.txt -> 403 / 220001
  let mut c2 = begin_bob();
  let ans2 = c2.copy(&world, hooks, ("/pub/secret/vault.txt", 1), "/trunk/v.txt");
  assert_eq!(ans2.status, 403);
  assert!(String::from_utf8_lossy(&ans2.body).contains("220001"));

  // 3. PUT on denied /pub/secret/vault.txt -> 403 / 220001, zero MD5 leak
  let mut c3 = begin_bob();
  let ans3 = c3.put(
    &world,
    hooks,
    "/pub/secret/vault.txt",
    &Put {
      body: b"SVN\x00\x00\x01\x01\x02\x00\x01\x00",
      base_md5: None,
      result_md5: Some("11111111111111111111111111111111"),
      version_name: Some(1),
    },
  );
  let body3 = String::from_utf8_lossy(&ans3.body);
  assert_eq!(ans3.status, 403, "PUT secret must refuse 403: {body3}");
  assert!(!body3.contains("actual:"), "must not leak MD5: {body3}");

  // 4. Legitimate COPY /pub/ok.txt -> /trunk/copy.txt and PUT /trunk/new.txt succeed
  let mut c4 = begin_bob();
  assert_eq!(
    c4.copy(&world, hooks, ("/pub/ok.txt", 1), "/trunk/copy.txt")
      .status,
    201
  );
  assert_eq!(
    c4.put(
      &world,
      hooks,
      "/trunk/new.txt",
      &Put {
        body: HELLO_DELTA,
        base_md5: None,
        result_md5: Some("b1946ac92492d2347c6235b4d2611184"),
        version_name: None,
      },
    )
    .status,
    201
  );
}

/// Builds a version-0 svndiff creating `bytes` (length <= 63) from empty base.
fn svndiff_new(bytes: &[u8]) -> Vec<u8> {
  assert!(bytes.len() <= 63);
  let len = u8::try_from(bytes.len()).unwrap();
  let mut delta = Vec::with_capacity(10 + bytes.len());
  delta.extend_from_slice(b"SVN\x00\x00\x00");
  delta.extend_from_slice(&[len, 1, len, 0x80 | len]);
  delta.extend_from_slice(bytes);
  delta
}

/// Commits `work` and its `sink` into standalone `repo`, returning the committed revision number.
fn commit_dav_work(
  repo: &mut crate::migration::Standalone,
  work: Box<crate::commit::drive::Work>,
  sink: Box<dyn crate::commit::drive::TextSink>,
) -> Revision {
  let mut revision = RevisionToCommit::of_work(*work, NOW).unwrap();
  let identities: Vec<_> = revision.stored.keys().copied().collect();
  for id in identities {
    if let Some(bytes) = sink.sealed(&id) {
      revision.stored.remove(&id);
      revision.contents.insert(id, bytes.into_owned());
    }
  }
  repo.commit(revision).unwrap()
}

/// Seeds a standalone repository with `%20`-named files alongside space-named siblings to test
/// `DavCommit::copy`.
fn seeded_percent_copy_repo() -> crate::migration::Standalone {
  let mut repo = crate::migration::Standalone::new(empty());
  let hooks: Hooks<'_> = &passed;
  let setup_r1 = Setup {
    base_path: String::from("/"),
    repository_url: String::from("http://svn.example/repo"),
    filesystem: String::from("repo"),
    transaction: String::from("0-1"),
    locks: CommitLocks {
      user: Some(String::from("alice")),
      presented: BTreeMap::new(),
      keep: false,
    },
    now: NOW,
    room: ROOM,
    rules: None,
    revision_properties: transaction_properties(POST, Some("alice")).unwrap(),
  };
  let (work, sink) = {
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup_r1,
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(commit.mkcol(&world, hooks, "/trunk").status, 201);
    assert_eq!(commit.mkcol(&world, hooks, "/trunk/x y").status, 201);
    for (path, body) in [
      ("/trunk/foo%20bar.txt", b"PERCENT_FILE_CONTENT\n".as_slice()),
      ("/trunk/foo bar.txt", b"SPACE_FILE_CONTENT\n".as_slice()),
      (
        "/trunk/only_pct%20file.txt",
        b"ONLY_PERCENT_CONTENT\n".as_slice(),
      ),
      ("/trunk/x%20y", b"BENIGN_FILE\n".as_slice()),
      ("/trunk/x y/nested.txt", b"NESTED_IN_DIR\n".as_slice()),
    ] {
      let delta = svndiff_new(body);
      let put = Put {
        body: &delta,
        base_md5: None,
        result_md5: None,
        version_name: None,
      };
      assert_eq!(commit.put(&world, hooks, path, &put).status, 201, "{path}");
    }
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("seed percent repo MERGE failed");
    };
    (work, sink)
  };
  assert_eq!(commit_dav_work(&mut repo, work, sink), 1);
  repo
}

/// Round-13 `R12-B3` (`DavCommit::copy` percent-encodes `source` once without double-decoding):
/// Do `DavCommit::copy` on already-decoded repository paths `/trunk/foo%20bar.txt` (with sibling
/// `/trunk/foo bar.txt`), `/trunk/only_pct%20file.txt`, and file `/trunk/x%20y` (with directory
/// `/trunk/x y`), then merge and land revision 2. Expect: all three copies return `201`, commit
/// cleanly as `NodeKind::File`, and carry the exact `%20`-named source bytes without copying the
/// space-named sibling or failing `E160013` / `KindMismatch`.
#[test]
fn round13_r12_b3_dav_copy_percent_encodes_source_without_double_decoding() {
  let mut repo = seeded_percent_copy_repo();
  let hooks: Hooks<'_> = &passed;
  let setup_r2 = Setup {
    base_path: String::from("/"),
    repository_url: String::from("http://svn.example/repo"),
    filesystem: String::from("repo"),
    transaction: String::from("1-2"),
    locks: CommitLocks {
      user: Some(String::from("alice")),
      presented: BTreeMap::new(),
      keep: false,
    },
    now: NOW,
    room: ROOM,
    rules: None,
    revision_properties: transaction_properties(POST, Some("alice")).unwrap(),
  };
  let (work, sink) = {
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup_r2,
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    for (src, dst) in [
      ("/trunk/foo%20bar.txt", "/trunk/copy1.txt"),
      ("/trunk/only_pct%20file.txt", "/trunk/copy2.txt"),
      ("/trunk/x%20y", "/trunk/copy3"),
    ] {
      let ans = commit.copy(&world, hooks, (src, 1), dst);
      assert_eq!(
        ans.status,
        201,
        "COPY {src} -> {dst} failed: {}",
        String::from_utf8_lossy(&ans.body)
      );
    }
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("MERGE after percent-encoded COPY failed");
    };
    (work, sink)
  };
  assert_eq!(commit_dav_work(&mut repo, work, sink), 2);
  for (path, expected) in [
    ("/trunk/copy1.txt", b"PERCENT_FILE_CONTENT\n".as_slice()),
    ("/trunk/copy2.txt", b"ONLY_PERCENT_CONTENT\n".as_slice()),
    ("/trunk/copy3", b"BENIGN_FILE\n".as_slice()),
  ] {
    let node = repo.index().node(path, 2).unwrap().unwrap();
    assert_eq!(node.kind(), NodeKind::File, "{path} must be a file");
    let text = node.text().unwrap();
    assert_eq!(
      repo.text(&text.identity).as_deref(),
      Some(expected),
      "{path} copied wrong source bytes"
    );
  }
}

/// Round-13 P3 (`DavCommit::begin_put` & `change_properties` check read access before node kind):
/// Do issue `PUT` (`version_name: None`) and `PROPPATCH` as `bob` (`Allow Read /`, `Deny Read
/// /pub/secret`, `Allow Submit /trunk`) against unreadable file `/pub/secret/vault.txt`,
/// unreadable dir `/pub/secret`, unreadable absent `/pub/secret/nope`, and readable-but-unwritable
/// `/pub/ok.txt` & `/pub`. Expect: every unreadable path returns `403` with `220001` uniformly (no
/// `220001`-vs-`220004` file-vs-dir existence oracle), while readable-but-unwritable `/pub/ok.txt`
/// and `/pub` still return `403` with `220004`.
#[test]
fn round13_p3_dav_begin_put_and_proppatch_check_read_before_node_kind() {
  let repo = seeded_secret_repo();
  let hooks: Hooks<'_> = &passed;
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let begin_bob = || {
    let mut s = setup(&repo);
    s.rules = Some(bob_commit_rules());
    DavCommit::begin(
      s,
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap()
  };
  let put_none = Put {
    body: HELLO_DELTA,
    base_md5: None,
    result_md5: None,
    version_name: None,
  };
  for path in [
    "/pub/secret/vault.txt",
    "/pub/secret",
    "/pub/secret/nope.txt",
  ] {
    let mut c_put = begin_bob();
    let ans = c_put.put(&world, hooks, path, &put_none);
    let body = String::from_utf8_lossy(&ans.body);
    assert_eq!(ans.status, 403, "PUT {path}: {body}");
    assert!(
      body.contains("220001"),
      "PUT {path} must return 220001 uniformly: {body}"
    );

    let mut c_prop = begin_bob();
    let ans_prop = c_prop.proppatch(&world, hooks, (path, None), (PROPPATCH, &BOUNDS));
    let body_prop = String::from_utf8_lossy(&ans_prop.body);
    assert_eq!(ans_prop.status, 403, "PROPPATCH {path}: {body_prop}");
    assert!(
      body_prop.contains("220001"),
      "PROPPATCH {path} must return 220001 uniformly: {body_prop}"
    );
  }

  // Positive control: readable-but-unwritable paths still return 220004 (Unwritable).
  let mut c_pub_put = begin_bob();
  let pub_put = c_pub_put.put(&world, hooks, "/pub/new.txt", &put_none);
  assert_eq!(pub_put.status, 403);
  assert!(
    String::from_utf8_lossy(&pub_put.body).contains("220004"),
    "readable unwritable PUT must still return 220004: {}",
    String::from_utf8_lossy(&pub_put.body)
  );
  let mut c_pub_prop = begin_bob();
  let pub_prop = c_pub_prop.proppatch(&world, hooks, ("/pub", None), (PROPPATCH, &BOUNDS));
  assert_eq!(pub_prop.status, 403);
  assert!(
    String::from_utf8_lossy(&pub_prop.body).contains("220004"),
    "readable unwritable PROPPATCH must still return 220004: {}",
    String::from_utf8_lossy(&pub_prop.body)
  );
}

/// Round-13 P4 (`index_node_kind` formats `IndexRefusal` as Subversion prose, not Rust Debug):
/// Do probe `index_node_kind` on non-canonical path `"/trunk//bad"`. Expect: `160005` error body
/// contains human-readable Subversion prose and zero Rust Debug struct formatting (`PathSyntax {`).
#[test]
fn round13_p4_dav_index_node_kind_formats_prose_not_debug() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let err = index_node_kind(&world, "/trunk//bad", 1).expect_err("non-canonical path must fail");
  let body = String::from_utf8_lossy(&err.body);
  assert!(body.contains("160005"), "expected 160005: {body}");
  assert!(
    !body.contains("PathSyntax {"),
    "DAV error body must not leak Rust Debug formatting: {body}"
  );
}

/// Round-14 P3 (`DavCommit::copy` `PathSyntax` formatting): Do invoke `DavCommit::copy` with
/// non-absolute source path `"relative/bad"` under active `CommitRules`. Expect: `160005` error
/// body carries `"Invalid filesystem path syntax: 'relative/bad'"` rather than `"Access denied"`.
#[test]
fn round14_p3_dav_copy_path_syntax_formats_prose_not_access_denied() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let mut s = setup(&repo);
  s.rules = Some(bob_commit_rules());
  let mut commit = DavCommit::begin(
    s,
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let ans = commit.copy(&world, hooks, ("relative/bad", 1), "/trunk/copy");
  let body = String::from_utf8_lossy(&ans.body);
  assert!(body.contains("160005"), "expected 160005: {body}");
  assert!(
    body.contains("Invalid filesystem path syntax: 'relative/bad'"),
    "expected PathSyntax prose, got: {body}"
  );
  assert!(
    !body.contains("Access denied"),
    "PathSyntax must not masquerade as Access denied: {body}"
  );
}

/// Round-15 `R14-B4` (`DavCommit::present` enforces live `CommitRules` on presented lock paths):
/// Do call `DavCommit::present` on denied `/secret/top.txt` and on allowed `/trunk/ok.txt` under
/// `bob_commit_rules()`. Expect: denied path returns `Err(403)` (`220004 Access denied`) without
/// recording the token in `pending_tokens()`, while allowed path succeeds and records the token.
#[test]
fn round15_r14_b4_dav_commit_present_refuses_unauthorized_lock_path() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let mut s = setup(&repo);
  s.rules = Some(bob_commit_rules());
  let mut commit = DavCommit::begin(
    s,
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let err = commit
    .present("/secret/top.txt", "opaquelocktoken:denied")
    .expect_err("presenting lock on denied path must fail");
  assert_eq!(err.status, 403);
  let body = String::from_utf8_lossy(&err.body);
  assert!(body.contains("220004"), "expected 220004: {body}");
  assert!(commit.pending_tokens().is_empty());

  commit
    .present("/trunk/ok.txt", "opaquelocktoken:allowed")
    .expect("presenting lock on writable path must succeed");
  assert_eq!(
    commit.pending_tokens(),
    vec![(
      "/trunk/ok.txt".to_owned(),
      "opaquelocktoken:allowed".to_owned()
    )]
  );
}

/// Helper: asserts `proppatch_revision_properties` rejects `body` with HTTP 400 and expected
/// Subversion error code `code`, leaving `svn:log` intact.
fn assert_bad_wbl_proppatch(commit: &mut DavCommit, body: &[u8], code: &str, label: &str) {
  let ans = commit.proppatch_revision_properties((body, &BOUNDS));
  let text = String::from_utf8_lossy(&ans.body);
  assert_eq!(ans.status, 400, "{label}: expected HTTP 400, got {text}");
  assert!(
    text.contains(code),
    "{label}: expected errcode {code}, got {text}"
  );
}

/// Helper: asserts every mutating `DavCommit` method is rejected with `409 Conflict` (`160019`)
/// while paused in `MergeStep::Hook(Due::PreCommit)`, without marking `commit.over()`.
fn assert_paused_dav_commit_rejects_mutations(
  commit: &mut DavCommit,
  world: &World<'_, Repository>,
) {
  let hooks: Hooks<'_> = &|_| Ok(());
  let wbl_race = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>MUTATED-MID-PRECOMMIT</S:log></D:prop></D:set></D:propertyupdate>";
  let cases = [
    (
      "proppatch_wbl",
      commit.proppatch_revision_properties((wbl_race, &BOUNDS)),
    ),
    ("mkcol", commit.mkcol(world, hooks, "/trunk/paused-dir")),
    ("delete", commit.delete(world, hooks, "/trunk/ok.txt", None)),
    (
      "copy",
      commit.copy(world, hooks, ("/pub/ok.txt", 1), "/trunk/paused-copy"),
    ),
    (
      "proppatch",
      commit.proppatch(world, hooks, ("/trunk/ok.txt", None), (PROPPATCH, &BOUNDS)),
    ),
    (
      "begin_put",
      commit
        .begin_put(
          world,
          hooks,
          "/trunk/paused.txt",
          &PutStart {
            base_md5: None,
            result_md5: None,
            version_name: None,
          },
        )
        .expect_err("begin_put during pre-commit must fail"),
    ),
    (
      "present",
      commit
        .present("/trunk/ok.txt", "opaquelocktoken:paused")
        .expect_err("present during pre-commit must fail"),
    ),
    (
      "check_out",
      commit
        .check_out("/trunk/ok.txt", 1)
        .expect_err("check_out during pre-commit must fail"),
    ),
    (
      "keep_locks",
      commit
        .keep_locks(true)
        .expect_err("keep_locks during pre-commit must fail"),
    ),
  ];
  for (label, ans) in cases {
    let text = String::from_utf8_lossy(&ans.body);
    assert_eq!(
      ans.status, 409,
      "{label}: expected 409 Conflict, got {text}"
    );
    assert!(
      text.contains("160019"),
      "{label}: expected SVN_ERR_FS_NOT_MUTABLE (160019), got {text}"
    );
    assert!(!commit.over(), "{label}: must not abort paused commit");
  }
  let MergeStep::Done(Merged::Refused(second_merge)) = commit.merge_hooked(world) else {
    panic!("second concurrent merge_hooked during pre-commit must be refused");
  };
  assert_eq!(second_merge.status, 409);
  assert!(String::from_utf8_lossy(&second_merge.body).contains("160019"));
  assert!(!commit.over(), "second merge must not abort paused commit");
}

/// Round-16 `R15-B2` (`DavCommit::proppatch_revision_properties` validates revprops via
/// `validate_prop` AND all mutating methods refuse calls while paused in `pre-commit` or after
/// end): Do send forbidden `svn:entry:*`, `svn:wc:*`, non-UTF-8 `svn:log`, CR in `svn:log`, and
/// bogus `svn:date` via `proppatch_revision_properties`; then step into `MergeStep::Hook` and
/// attempt concurrent `proppatch_revision_properties`, `mkcol`, `delete`, `copy`, `proppatch`,
/// `begin_put`, `present`, and a second `merge_hooked`; finally `resume_merge(Ok(()))` and retry
/// `proppatch_revision_properties` after end. Expect: invalid revprops return `400` without
/// mutating revprops; mid-`pre-commit` mutations return `409` (`160019`) without aborting the
/// commit; `resume_merge` succeeds with the pre-hook `svn:log`; post-end returns `404` (`160007`).
#[test]
fn round16_r15_b2_dav_proppatch_wbl_validates_and_rejects_mid_precommit_mutations() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let mut commit = DavCommit::begin(
    setup(&repo),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let good = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>APPROVED-LOG</S:log></D:prop></D:set></D:propertyupdate>";
  assert_eq!(
    commit.proppatch_revision_properties((good, &BOUNDS)).status,
    207
  );

  let bad_entry = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>SHOULD-ROLLBACK</S:log><S:entry:committed-rev>9</S:entry:committed-rev>\
</D:prop></D:set></D:propertyupdate>";
  assert_bad_wbl_proppatch(&mut commit, bad_entry, "165002", "svn:entry:*");

  let bad_wc = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:wc:ra_dav:version-url>/x</S:wc:ra_dav:version-url></D:prop></D:set></D:propertyupdate>";
  assert_bad_wbl_proppatch(&mut commit, bad_wc, "165002", "svn:wc:*");

  let bad_cr = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>LINE1&#13;&#10;LINE2</S:log></D:prop></D:set></D:propertyupdate>";
  assert_bad_wbl_proppatch(&mut commit, bad_cr, "125005", "non-LF svn:log");

  let bad_utf8 = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:V=\"http://subversion.tigris.org/xmlns/dav/\" \
xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log V:encoding=\"base64\">//8=</S:log></D:prop></D:set></D:propertyupdate>";
  assert_bad_wbl_proppatch(&mut commit, bad_utf8, "125005", "non-UTF8 svn:log");

  let bad_date = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:date>not-a-date</S:date></D:prop></D:set></D:propertyupdate>";
  assert_bad_wbl_proppatch(&mut commit, bad_date, "125005", "bad svn:date");

  let MergeStep::Hook(Due::PreCommit { .. }) = commit.merge_hooked(&world) else {
    panic!("merge_hooked must pause at Due::PreCommit");
  };
  assert_paused_dav_commit_rejects_mutations(&mut commit, &world);

  let Merged::Accepted(work, _) = commit.resume_merge(&world, Ok(())) else {
    panic!("resume_merge must succeed after rejected concurrent mutations");
  };
  let log = work
    .revision_properties
    .iter()
    .find(|(name, _)| name == b"svn:log")
    .map(|(_, value)| value.as_slice());
  assert_eq!(log, Some(b"APPROVED-LOG".as_slice()));
  assert!(
    !work
      .revision_properties
      .iter()
      .any(|(name, _)| name.starts_with(b"svn:entry:") || name.starts_with(b"svn:wc:")),
    "forbidden revprops must never appear in Work"
  );

  let after = commit.proppatch_revision_properties((good, &BOUNDS));
  assert_eq!(after.status, 404);
  assert!(String::from_utf8_lossy(&after.body).contains("160007"));
}

/// Round-16 `R15-S1` (`DavCommit::node_kind` guards `row.kind == NodeKind::Directory` before
/// descending into `row.copy_from`): Do copy file `/pub/ok.txt` to `/trunk/copied.txt`, then
/// query `node_kind` for a synthetic descendant with non-canonical syntax beneath the copied file
/// and attempt a `PUT` beneath it. Expect: `node_kind` short-circuits to `Ok(None)` without
/// probing `world.index` under the file copy source, and `PUT` refuses `160016` (not a directory).
#[test]
fn round16_r15_s1_dav_node_kind_ignores_copied_file_copy_from_for_descendants() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let mut commit = DavCommit::begin(
    setup(&repo),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  assert_eq!(
    commit
      .copy(&world, hooks, ("/pub/ok.txt", 1), "/trunk/copied.txt")
      .status,
    201
  );
  assert_eq!(
    commit.node_kind(&world, "trunk/copied.txt/sub//bad"),
    Ok(None),
    "copied file row must short-circuit to Ok(None) without querying copy source in index"
  );
  let put = Put {
    body: HELLO_DELTA,
    base_md5: None,
    result_md5: None,
    version_name: None,
  };
  let ans = commit.put(&world, hooks, "/trunk/copied.txt/nested", &put);
  let text = String::from_utf8_lossy(&ans.body);
  assert!(
    ans.status >= 400 && text.contains("160016"),
    "PUT beneath copied file must refuse 160016 NOT_DIRECTORY, got {text}"
  );
}

/// Round-16 `R15-S2` (`DavCommit::copy` preserves typed `IndexRefusal` codes and marks
/// `self.over = true` on refusal): Do call `DavCommit::copy` with (1) nonexistent future revision
/// `999`, (2) non-canonical source path `"/pub//ok.txt"` (rules unset), and (3) missing path
/// `"/pub/nope.txt"`. Expect: (1) `404` with `160006` (`No such revision 999`), (2) `500` with
/// `160005` (`Invalid filesystem path syntax`), (3) `404` with `160013` (`File not found`), and
/// `commit.over() == true` after every refusal.
#[test]
fn round16_r15_s2_dav_copy_preserves_typed_index_refusals_and_ends_transaction() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let cases = [
    ("/pub/ok.txt", 999, 404, "160006", "No such revision 999"),
    (
      "/pub//ok.txt",
      1,
      500,
      "160005",
      "Invalid filesystem path syntax",
    ),
    ("/pub/nope.txt", 1, 404, "160013", "File not found"),
  ];
  for (source, rev, status, code, needle) in cases {
    let mut commit = DavCommit::begin(
      setup(&repo),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    let ans = commit.copy(&world, hooks, (source, rev), "/trunk/copy-dst");
    let text = String::from_utf8_lossy(&ans.body);
    assert_eq!(ans.status, status, "{source}@{rev}: {text}");
    assert!(
      text.contains(code),
      "{source}@{rev}: expected {code} in {text}"
    );
    assert!(
      text.contains(needle),
      "{source}@{rev}: expected {needle} in {text}"
    );
    assert!(
      commit.over(),
      "{source}@{rev}: refused copy must set self.over = true"
    );
  }
}

fn assert_paused_abort_not_mutable(
  commit: &mut DavCommit,
  world: &World<'_, Repository>,
  hooks: Hooks<'_>,
  label: &str,
) {
  let ans = commit.abort(world, hooks);
  let text = String::from_utf8_lossy(&ans.body);
  assert_eq!(ans.status, 409, "{label}: {text}");
  assert!(text.contains("160019"), "{label} must carry 160019: {text}");
  assert!(!commit.over(), "{label} must not set commit.over()");
}

fn assert_pre_commit_abort_and_idempotent_closed(
  repo: &Repository,
  world: &World<'_, Repository>,
  hooks: Hooks<'_>,
) {
  let mut commit = DavCommit::begin(
    setup(repo),
    world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  assert_eq!(commit.mkcol(world, hooks, "/trunk/r17-b3").status, 201);
  assert!(matches!(
    commit.merge_hooked(world),
    MergeStep::Hook(Due::PreCommit { .. })
  ));
  assert_paused_abort_not_mutable(&mut commit, world, hooks, "pre-commit abort");
  assert!(matches!(
    commit.resume_merge(world, Ok(())),
    Merged::Accepted(_, _)
  ));
  assert!(commit.over());
  assert_eq!(commit.abort(world, hooks).status, 204);
}

fn assert_start_commit_and_driving_abort(
  repo: &Repository,
  world: &World<'_, Repository>,
  hooks: Hooks<'_>,
) {
  let (mut start_commit, due) = DavCommit::begin_hooked(
    setup(repo),
    world,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin_hooked must succeed");
  assert!(matches!(due, Some(Due::StartCommit { .. })));
  assert_paused_abort_not_mutable(&mut start_commit, world, hooks, "start-commit abort");
  assert!(start_commit.resume_begin(world, Ok(())).is_ok());
  assert_eq!(start_commit.abort(world, hooks).status, 204);
  assert!(start_commit.over());
}

/// Round-17 `R16-B3` (`DavCommit::abort` guards `Phase::Waiting(_)` so concurrent `DELETE` during
/// `start-commit` or `pre-commit` returns `409 Conflict` / `160019` without ending the transaction,
/// while `Phase::Driving` aborts `204` and closed commits answer `204` idempotently):
/// Do pause a `DavCommit` in `MergeStep::Hook(Due::PreCommit)`, call `abort`, verify `409/160019`
/// and `!commit.over()`, then resume cleanly to `Merged::Accepted`; also verify `abort` during
/// `BeginStep::Hook(Due::StartCommit)` returns `409/160019`, active `Phase::Driving` returns `204`
/// with `commit.over()`, and repeated `abort` on an already-closed commit returns `204`.
#[test]
fn round17_r16_b3_dav_abort_rejects_paused_commit_and_aborts_driving_commit() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  assert_pre_commit_abort_and_idempotent_closed(&repo, &world, hooks);
  assert_start_commit_and_driving_abort(&repo, &world, hooks);
}

/// Round-17 `R16-S4` (`DavCommit::proppatch_revision_properties` applies sets and removals in XML
/// document order after atomic `validate_prop`): Do send (1) `<D:set>` then `<D:remove>` of the
/// same custom revprop in one `PROPPATCH`, (2) `<D:remove>` then `<D:set>` of the same revprop,
/// and (3) invalid `<D:set>` (`\r` in `svn:log`) followed by `<D:remove>` of `svn:log`. Expect:
/// (1) revprop is absent, (2) revprop holds the set value, and (3) atomically refuses `400`
/// (`125005`) while preserving the pre-existing `svn:log`.
#[test]
fn round17_r16_s4_dav_proppatch_wbl_preserves_xml_document_order() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let mut commit = DavCommit::begin(
    setup(&repo),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();

  let seed_log = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>KEEP-ME</S:log></D:prop></D:set></D:propertyupdate>";
  assert_eq!(
    commit
      .proppatch_revision_properties((seed_log, &BOUNDS))
      .status,
    207
  );

  // (1) set then remove in one PROPPATCH -> property must be absent.
  let set_then_remove = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
<D:set><D:prop><C:order-prop>first</C:order-prop></D:prop></D:set>\
<D:remove><D:prop><C:order-prop/></D:prop></D:remove></D:propertyupdate>";
  assert_eq!(
    commit
      .proppatch_revision_properties((set_then_remove, &BOUNDS))
      .status,
    207
  );
  assert!(
    !commit
      .drive
      .pending()
      .revision_properties
      .iter()
      .any(|(k, _)| k == b"order-prop"),
    "set followed by remove must leave order-prop absent"
  );

  // (2) remove then set in one PROPPATCH -> property must hold "second".
  let remove_then_set = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
<D:remove><D:prop><C:order-prop/></D:prop></D:remove>\
<D:set><D:prop><C:order-prop>second</C:order-prop></D:prop></D:set></D:propertyupdate>";
  assert_eq!(
    commit
      .proppatch_revision_properties((remove_then_set, &BOUNDS))
      .status,
    207
  );
  assert!(
    commit
      .drive
      .pending()
      .revision_properties
      .contains(&(b"order-prop".to_vec(), b"second".to_vec())),
    "remove followed by set must hold second"
  );

  // (3) invalid set then remove -> atomic 400 (125005) and existing svn:log preserved.
  let bad_set_then_remove = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>BAD&#13;LOG</S:log></D:prop></D:set>\
<D:remove><D:prop><S:log/></D:prop></D:remove></D:propertyupdate>";
  assert_bad_wbl_proppatch(&mut commit, bad_set_then_remove, "125005", "bad set+remove");
  assert!(
    commit
      .drive
      .pending()
      .revision_properties
      .contains(&(b"svn:log".to_vec(), b"KEEP-ME".to_vec())),
    "atomic refusal must preserve existing svn:log"
  );
}

/// Round-18 `R17-S2` (`DavCommit::begin_hooked` aligns `validate_prop` refusals with DeltaV v1
/// `PROPPATCH !svn/wbl` HTTP `400 Bad Request` while preserving HTTP `500` on `start-commit` hook
/// execution failures): Do begin transactions with invalid revprops (`\r` in `svn:log`, non-UTF-8
/// `svn:log`, bogus `svn:date`, `svn:entry:*`, `svn:wc:*`), and also fail `resume_begin` with a
/// hook-spawn error (`165002`). Expect: every invalid revprop returns HTTP `400` with its typed
/// code (`125005` / `165002`), while `resume_begin`'s hook failure stays HTTP `500`.
#[test]
fn round18_r17_s2_begin_hooked_maps_validate_prop_to_400_and_keeps_hook_failure_500() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let cases: [(&[u8], &[u8], &str); 5] = [
    (b"svn:log", b"bad\r\nlog", "125005"),
    (b"svn:log", b"\xff\xfe", "125005"),
    (b"svn:date", b"not-a-date", "125005"),
    (b"svn:entry:committed-rev", b"99", "165002"),
    (b"svn:wc:ra_dav:version-url", b"/v", "165002"),
  ];
  for (name, value, expected_code) in cases {
    let mut s = setup(&repo);
    s.revision_properties = vec![(name.to_vec(), value.to_vec())];
    let Err(ans) =
      DavCommit::begin_hooked(s, &world, Box::new(crate::commit::drive::HeldTexts::new()))
    else {
      panic!(
        "invalid revprop {:?} must fail begin_hooked",
        String::from_utf8_lossy(name)
      );
    };
    let text = String::from_utf8_lossy(&ans.body);
    assert_eq!(
      ans.status,
      400,
      "invalid revprop {:?} must return HTTP 400, got {}: {text}",
      String::from_utf8_lossy(name),
      ans.status
    );
    assert!(
      text.contains(&format!("errcode=\"{expected_code}\"")),
      "expected errcode {expected_code}: {text}"
    );
  }

  // Hook execution failure (165002) during resume_begin must stay HTTP 500.
  let (mut commit, due) = DavCommit::begin_hooked(
    setup(&repo),
    &world,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("valid begin_hooked");
  assert!(due.is_some());
  let hook_err = commit
    .resume_begin(
      &world,
      Err(vec![(
        165_002,
        "Failed to start start-commit hook".to_owned(),
      )]),
    )
    .expect_err("hook failure must refuse");
  assert_eq!(hook_err.status, 500, "hook spawn failure must remain 500");
}

/// Asserts `answer` is HTTP `409 Conflict` carrying `160019` (`SVN_ERR_FS_NOT_MUTABLE`).
fn assert_not_mutable_409(answer: &HttpAnswer, label: &str) {
  let text = String::from_utf8_lossy(&answer.body);
  assert_eq!(answer.status, 409, "{label}: expected 409, got {text}");
  assert!(
    text.contains("160019"),
    "{label}: expected 160019 in {text}"
  );
}

/// Exercises every mutating `DavCommit` method while a streaming PUT (`put_id`) is open, asserting
/// all refuse `409 / 160019` without setting `over()` or disturbing the active PUT.
fn assert_all_verbs_refused_mid_put(
  commit: &mut DavCommit,
  world: &World<'_, Repository>,
  hooks: Hooks<'_>,
  put_id: u64,
) {
  let start = PutStart {
    base_md5: None,
    result_md5: None,
    version_name: None,
  };
  let err_put = commit
    .begin_put(world, hooks, "/other.txt", &start)
    .expect_err("concurrent begin_put");
  assert_not_mutable_409(&err_put, "begin_put");
  assert_not_mutable_409(&commit.mkcol(world, hooks, "/dir"), "mkcol");
  assert_not_mutable_409(
    &commit.delete(world, hooks, "/trunk/ok.txt", None),
    "delete",
  );
  assert_not_mutable_409(
    &commit.copy(world, hooks, ("/trunk/ok.txt", 1), "/copied.txt"),
    "copy",
  );
  assert_not_mutable_409(
    &commit.proppatch(world, hooks, ("/trunk/ok.txt", None), (PROPPATCH, &BOUNDS)),
    "proppatch",
  );
  assert_not_mutable_409(
    &commit.proppatch_revision_properties((PROPPATCH, &BOUNDS)),
    "wbl proppatch",
  );
  assert_not_mutable_409(
    &commit.check_out("/trunk/ok.txt", 1).expect_err("check_out"),
    "check_out",
  );
  assert_not_mutable_409(
    &commit
      .present("/trunk/ok.txt", "opaquelocktoken:x")
      .expect_err("present"),
    "present",
  );
  assert_not_mutable_409(
    &commit
      .present_all(&[("/trunk/ok.txt".to_owned(), "opaquelocktoken:x".to_owned())])
      .expect_err("present_all"),
    "present_all",
  );
  assert_not_mutable_409(
    &commit.keep_locks(true).expect_err("keep_locks"),
    "keep_locks",
  );
  let MergeStep::Done(Merged::Refused(merge_err)) = commit.merge_hooked(world) else {
    panic!("concurrent merge_hooked must refuse 409");
  };
  assert_not_mutable_409(&merge_err, "merge_hooked");
  assert_not_mutable_409(&commit.abort(world, hooks), "abort");
  let wrong_id = put_id.saturating_add(99);
  assert_not_mutable_409(
    &commit
      .put_chunk(world, hooks, wrong_id, b"bad")
      .expect_err("wrong put_id chunk"),
    "wrong put_id chunk",
  );
  assert_not_mutable_409(&commit.end_put(world, hooks, wrong_id), "wrong put_id end");
  commit.abandon_put(world, hooks, wrong_id);
  assert!(!commit.over());
  assert!(commit.is_putting(put_id));
}

/// Round-19 `R18-W1` (`DavCommit` streaming PUT mutability, monotonic `put_id`, and `abandon_put`):
/// Do begin a streaming PUT, verify every concurrent mutating/abort/merge/wrong-`put_id` call
/// refuses `409 / 160019` without disturbing the active PUT, finish and merge cleanly, then open a
/// second transaction and call `abandon_put(active_id)` mid-stream. Expect: the first transaction
/// commits intact bytes and verified MD5; the abandoned transaction closes (`over() == true`) and
/// refuses a subsequent `merge_hooked` with `404 / 160007`.
#[test]
fn round19_r18_w1_dav_streaming_put_mutability_put_id_and_abandon() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &passed;
  let mut commit = DavCommit::begin(
    setup(&repo),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let start = PutStart {
    base_md5: None,
    result_md5: Some("b1946ac92492d2347c6235b4d2611184"),
    version_name: None,
  };
  let put_id = commit
    .begin_put(&world, hooks, "/trunk/a.txt", &start)
    .unwrap();
  assert!(!commit.is_driving());
  assert!(commit.is_putting(put_id));
  commit
    .put_chunk(&world, hooks, put_id, &HELLO_DELTA[..4])
    .unwrap();
  assert_all_verbs_refused_mid_put(&mut commit, &world, hooks, put_id);
  commit
    .put_chunk(&world, hooks, put_id, &HELLO_DELTA[4..])
    .unwrap();
  assert_eq!(commit.end_put(&world, hooks, put_id).status, 201);
  assert!(commit.is_driving());
  assert!(!commit.is_putting(put_id));
  let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
    panic!("first transaction must merge cleanly");
  };
  let texts: Vec<Vec<u8>> = work
    .texts
    .iter()
    .filter_map(|id| sink.sealed(id).map(|b| b.into_owned()))
    .collect();
  assert_eq!(texts, vec![b"hello\n".to_vec()]);

  let mut abandoned = DavCommit::begin(
    setup(&repo),
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let id2 = abandoned
    .begin_put(&world, hooks, "/trunk/dropped.txt", &start)
    .unwrap();
  abandoned
    .put_chunk(&world, hooks, id2, &HELLO_DELTA[..4])
    .unwrap();
  abandoned.abandon_put(&world, hooks, id2);
  assert!(abandoned.over());
  let MergeStep::Done(Merged::Refused(err)) = abandoned.merge_hooked(&world) else {
    panic!("abandoned transaction must refuse merge");
  };
  assert_eq!(err.status, 404);
  assert!(String::from_utf8_lossy(&err.body).contains("160007"));
}

/// Round-19 `R18-S1` (`DavCommit::present_all` atomicity): Do present a mixed batch where the
/// first path (`/trunk/ok.txt`) is authorized and the second (`/pub/secret/vault.txt`) is denied.
/// Expect: HTTP `403` refusal and `pending_tokens()` stays empty (zero partial lock presentation).
#[test]
fn round19_r18_s1_present_all_is_atomic_on_mixed_authz() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let mut s = setup(&repo);
  let text = b"[/]\nalice = rw\n[/pub/secret]\nalice =\n";
  let rules_doc =
    crate::authz::Authz::parse(text, None, crate::authz::Bounds::of(text, None)).unwrap();
  s.rules = Some(crate::commit::drive::CommitRules::Unified(
    rules_doc.rules(b"repo", crate::authz::Principal::User(b"alice")),
  ));
  let mut commit = DavCommit::begin(
    s,
    &world,
    &passed,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .unwrap();
  let err = commit
    .present_all(&[
      (
        "/trunk/ok.txt".to_owned(),
        "opaquelocktoken:good-one".to_owned(),
      ),
      (
        "/pub/secret/vault.txt".to_owned(),
        "opaquelocktoken:denied-two".to_owned(),
      ),
    ])
    .expect_err("mixed batch must fail authz");
  assert_eq!(err.status, 403);
  assert!(
    commit.pending_tokens().is_empty(),
    "atomic present_all must leave zero tokens recorded on 403"
  );
}

/// Round-19 `R18-S2` (`PROPPATCH !svn/txr` maps `DriveRefusal::NotRegular` `165002` to `400`):
/// Do send `PROPPATCH` setting `svn:wc:ra_dav:version-url` and `svn:entry:committed-rev` on both
/// a file and a directory. Expect: HTTP `400 Bad Request` carrying `errcode="165002"`.
#[test]
fn round19_r18_s2_txr_proppatch_maps_not_regular_to_400() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let bodies: [(&str, &[u8]); 2] = [
    (
      "/trunk/ok.txt",
      b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\"><D:set><D:prop>\
<S:wc:ra_dav:version-url>/v</S:wc:ra_dav:version-url></D:prop></D:set></D:propertyupdate>",
    ),
    (
      "/trunk",
      b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\"><D:set><D:prop>\
<S:entry:committed-rev>99</S:entry:committed-rev></D:prop></D:set></D:propertyupdate>",
    ),
  ];
  for (path, body) in bodies {
    let mut commit = DavCommit::begin(
      setup(&repo),
      &world,
      &passed,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    let ans = commit.proppatch(&world, &passed, (path, None), (body, &BOUNDS));
    let text = String::from_utf8_lossy(&ans.body);
    assert_eq!(ans.status, 400, "{path} must return 400, got {text}");
    assert!(
      text.contains("errcode=\"165002\""),
      "{path} must carry 165002: {text}"
    );
  }
}

/// Round-19 `R18-N2` (RFC 3986 §3.1 case-insensitive `opaquelocktoken:` scheme and strict RFC
/// 4918 §10.4.2 quoted `[entity-tag]`): Do parse mixed-case schemes and reject empty/unquoted
/// `[entity-tag]` conditions. Expect: uppercase/mixed-case lock tokens parse cleanly while `[]`,
/// `[   ]`, `[unquoted]`, `[W/]`, and `["a"x]` fail with `MalformedIfHeader`.
#[test]
fn round19_r18_n2_if_header_case_insensitive_scheme_and_strict_etag() {
  assert_eq!(
    DavCommit::if_lock_tokens(
      "(<OPAQUELOCKTOKEN:upper-1> <OpaqueLockToken:mixed-2> [\"ok\"] [W/\"weak\"] [\"\"])"
    ),
    Ok(vec![
      PresentedIfToken {
        resource: None,
        token: "OPAQUELOCKTOKEN:upper-1",
      },
      PresentedIfToken {
        resource: None,
        token: "OpaqueLockToken:mixed-2",
      },
    ])
  );
  for bad in [
    "([])",
    "([   ])",
    "([unquoted])",
    "([W/])",
    "([\"a\"extra])",
    "([\"unclosed])",
    "([W/\"x\\\"<opaquelocktoken:fake>]\"] <opaquelocktoken:real>)",
    "([\"bad space\"])",
  ] {
    assert_eq!(
      DavCommit::if_lock_tokens(bad),
      Err(MalformedIfHeader),
      "bad entity-tag must be rejected: {bad}"
    );
  }
}

/// Round-20 `R19-N1` (RFC 9110 §8.8.3 `opaque-tag = DQUOTE *etagc DQUOTE` where `\` is a literal
/// `etagc` with no escaping): Do parse `["foo\"]` and `[W/"foo\"]` alongside lock tokens and
/// reject `["a\"b"]` (closed at the first `"`) and control/space bytes. Expect: literal trailing
/// `\` ETags pass while unescaped-quote or non-`etagc` ETags fail with `MalformedIfHeader`.
#[test]
fn round20_r19_n1_if_header_etag_literal_backslash_rfc9110() {
  assert_eq!(
    DavCommit::if_lock_tokens("([\"foo\\\"] [W/\"bar\\\"] <opaquelocktoken:ok-1>)"),
    Ok(vec![PresentedIfToken {
      resource: None,
      token: "opaquelocktoken:ok-1",
    }])
  );
  for bad in ["([\"a\\\"b\"])", "([\"has space\"])", "([\"has\ttab\"])"] {
    assert_eq!(
      DavCommit::if_lock_tokens(bad),
      Err(MalformedIfHeader),
      "non-RFC9110 entity-tag must be rejected: {bad}"
    );
  }
}

/// Round-21 `R20-W3` (`DavCommit::is_idle_reapable` spares active hook waits and streaming PUTs
/// while allowing truly idle between-request and ended transactions to be reaped): Do step one
/// `DavCommit` through `start-commit` wait, idle `Phase::Driving`, active streaming `PUT`,
/// `pre-commit` wait, and finished `over()` states. Expect: `is_idle_reapable()` is `false`
/// during `start-commit`, streaming `PUT`, and `pre-commit`, and `true` while idle between
/// requests and after completion.
fn assert_put_and_merge_reapability(
  commit: &mut DavCommit,
  world: &World<'_, crate::migration::Repository>,
  hooks: Hooks<'_>,
) {
  let start = PutStart {
    base_md5: None,
    result_md5: Some("b1946ac92492d2347c6235b4d2611184"),
    version_name: None,
  };
  let put_id = commit
    .begin_put(world, hooks, "/trunk/reap.txt", &start)
    .expect("begin_put");
  assert!(
    !commit.is_idle_reapable(),
    "active streaming PUT must not be idle-reapable"
  );
  commit
    .put_chunk(world, hooks, put_id, HELLO_DELTA)
    .expect("put_chunk");
  assert_eq!(commit.end_put(world, hooks, put_id).status, 201);
  assert!(
    commit.is_idle_reapable(),
    "completed PUT returns transaction to idle-reapable state"
  );

  assert!(
    matches!(commit.merge_hooked(world), MergeStep::Hook(_)),
    "merge_hooked pauses for pre-commit"
  );
  assert!(
    !commit.is_idle_reapable(),
    "pre-commit wait must not be idle-reapable"
  );
  assert!(matches!(
    commit.resume_merge(world, Ok(())),
    Merged::Accepted(..)
  ));
  assert!(
    commit.is_idle_reapable(),
    "ended transaction is safe to reap"
  );
}

#[test]
fn round21_r20_w3_is_idle_reapable_spares_hooks_and_active_streaming_put() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &passed;
  let (mut commit, due) = DavCommit::begin_hooked(
    setup(&repo),
    &world,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin_hooked");
  assert!(due.is_some(), "begin_hooked pauses for start-commit");
  assert!(
    !commit.is_idle_reapable(),
    "start-commit wait must not be idle-reapable"
  );
  commit.resume_begin(&world, Ok(())).expect("resume_begin");
  assert!(
    commit.is_idle_reapable(),
    "idle between-request Driving transaction must be idle-reapable"
  );
  assert_put_and_merge_reapability(&mut commit, &world, hooks);
}

fn assert_r22_s3_dav_checkout_room(commit: &mut DavCommit) {
  assert_eq!(commit.check_out("/trunk/a", 1), Ok(()));
  for rev in 1..=8 {
    assert_eq!(commit.check_out("/trunk/a", rev), Ok(()));
  }
  assert_eq!(commit.checked_out("/trunk/a"), Some(8));
  let long_path = "/trunk/01234567890123456789012";
  let err_co = commit
    .check_out(long_path, 1)
    .expect_err("checked_out past room must fail");
  assert_eq!(err_co.status, 413);
  assert_eq!(commit.checked_out(long_path), None);
}

fn assert_r22_s3_dav_revprops_and_locks_room(commit: &mut DavCommit) {
  let err_rp = commit
    .change_revision_properties(&[(b"custom".to_vec(), Some(vec![b'x'; 25]))])
    .expect_err("revprop past room must fail");
  assert_eq!(err_rp.status, 413);
  assert_eq!(
    commit.change_revision_properties(&[(b"custom".to_vec(), Some(vec![b'x'; 10]))]),
    Ok(())
  );
  assert_eq!(
    commit.change_revision_properties(&[(b"custom".to_vec(), None)]),
    Ok(())
  );
  let err_lk = commit
    .present_all(&[("/trunk/ok.txt".to_owned(), "t".repeat(20))])
    .expect_err("present_all past room must fail");
  assert_eq!(err_lk.status, 413);
  assert!(commit.pending_tokens().is_empty());
  assert_eq!(
    commit.present_all(&[("/a".to_owned(), "tok".to_owned())]),
    Ok(())
  );
}

/// Round-23 `R22-S3` (`DavCommit` bounds `checked_out`, `revision_properties`, and
/// `locks.presented` against `setup.room` returning HTTP `413 Content Too Large` without mutating
/// state): Do begin a `DavCommit` with a small `room`, verify `check_out` charges new paths once
/// (re-checking-out an existing path does not double-charge) and returns `413` past `room` without
/// inserting, and verify `change_revision_properties` and `present_all` return `413` past `room`
/// without mutating state while removing revprops frees room for subsequent operations.
#[test]
fn round23_r22_s3_dav_commit_bounds_checked_out_revprops_and_locks_against_room() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &passed;
  let mut s = setup(&repo);
  s.revision_properties
    .retain(|(name, _)| name == b"svn:author");
  s.room = 40;
  let mut commit = DavCommit::begin(
    s,
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin");
  assert_r22_s3_dav_checkout_room(&mut commit);
  assert_r22_s3_dav_revprops_and_locks_room(&mut commit);
  assert_eq!(
    commit.pending_tokens(),
    vec![("/a".to_owned(), "tok".to_owned())]
  );
}

/// Round-24 `R23-S1` (node `PROPPATCH !svn/txr` exceeding `setup.room` returns HTTP `413` with
/// `210009` via unified `locking::convert_status`, never HTTP `500`): Do begin a `DavCommit` with
/// a tight `room` and send a node `PROPPATCH` on `/pub/ok.txt` whose property value exceeds `room`.
/// Expect: HTTP `413 Content Too Large` with `errcode="210009"`.
#[test]
fn round24_r23_s1_node_proppatch_room_exceeded_returns_413() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &passed;
  let mut s = setup(&repo);
  s.room = 64;
  let mut commit = DavCommit::begin(
    s,
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin");
  let big = "y".repeat(128);
  let body = format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
     <D:propertyupdate xmlns:D=\"DAV:\" xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
     <D:set><D:prop><C:big>{big}</C:big></D:prop></D:set></D:propertyupdate>"
  );
  let answer = commit.proppatch(
    &world,
    hooks,
    ("/pub/ok.txt", Some(1)),
    (body.as_bytes(), &BOUNDS),
  );
  assert_eq!(answer.status, 413);
  let text = String::from_utf8_lossy(&answer.body);
  assert!(
    text.contains("errcode=\"210009\""),
    "expected 210009 in DAV error body, got: {text}"
  );
}

/// Round-24 `R23-S2` (initial `POST !svn/me` `svn:log` reduces available `setup.room` inside
/// `DavCommit` for subsequent `present_all` / `change_revision_properties` calls, returning HTTP
/// `413` once combined bytes exceed `room`): Do begin a `DavCommit` with `room = 256 * 1024` and
/// a 200 KiB initial `svn:log`. Expect: presenting 80 KiB of lock tokens fails with HTTP `413`
/// (`210009`), while removing `svn:log` releases the 200 KiB back to `room`.
#[test]
fn round24_r23_s2_dav_initial_post_revprop_charges_room() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let hooks: Hooks<'_> = &passed;
  let mut s = setup(&repo);
  s.room = 256 * 1024;
  s.revision_properties = vec![
    (b"svn:author".to_vec(), b"alice".to_vec()),
    (b"svn:log".to_vec(), vec![b'z'; 200 * 1024]),
  ];
  let mut commit = DavCommit::begin(
    s,
    &world,
    hooks,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin");
  let over = commit
    .present_all(&[("/pub/ok.txt".to_owned(), "t".repeat(80 * 1024))])
    .expect_err("initial 200 KiB svn:log + 80 KiB lock token must exceed 256 KiB room");
  assert_eq!(over.status, 413);
  assert!(String::from_utf8_lossy(&over.body).contains("errcode=\"210009\""));
  assert_eq!(
    commit.change_revision_properties(&[(b"svn:log".to_vec(), None)]),
    Ok(())
  );
  assert_eq!(
    commit.present_all(&[("/pub/ok.txt".to_owned(), "t".repeat(80 * 1024))]),
    Ok(())
  );
}

/// Helper: seeds a two-revision repository where r1 creates `/trunk/a.txt` and r2 updates custom
/// properties on both root `/` and `/trunk`, leaving both directories at `created_revision == 2`.
fn r25_two_rev_dir_prop_repo() -> Repository {
  let mut repo = empty();
  let hooks: Hooks<'_> = &passed;
  let commit_rev = |repo: &mut Repository, run: &dyn Fn(&mut DavCommit, &World<'_, Repository>)| {
    let world = World {
      index: repo.index(),
      green: repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup(repo),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .expect("begin");
    run(&mut commit, &world);
    let Merged::Accepted(work, _texts) = commit.merge(&world, hooks) else {
      panic!("seed merge must accept");
    };
    let rev = RevisionToCommit::of_work(*work, NOW).expect("revision");
    repo.commit(rev).expect("commit seed");
  };
  commit_rev(&mut repo, &|commit, world| {
    assert_eq!(commit.mkcol(world, hooks, "/trunk").status, 201);
    let put = Put {
      body: HELLO_DELTA,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    assert_eq!(commit.put(world, hooks, "/trunk/a.txt", &put).status, 201);
  });
  commit_rev(&mut repo, &|commit, world| {
    let body = b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
      xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
      <D:set><D:prop><C:p>v2</C:p></D:prop></D:set></D:propertyupdate>";
    assert_eq!(
      commit
        .proppatch(world, hooks, ("/", Some(1)), (body, &BOUNDS))
        .status,
      207
    );
    assert_eq!(
      commit
        .proppatch(world, hooks, ("/trunk", Some(1)), (body, &BOUNDS))
        .status,
      207
    );
  });
  assert_eq!(repo.youngest(), 2);
  repo
}

/// Asserts a directory `PROPPATCH` returns `(expected_status, expected_errcode)`.
fn assert_dir_proppatch_refused(
  commit: &mut DavCommit,
  world: &World<'_, Repository>,
  path: &str,
  rev: Option<u64>,
  expected: (u16, &str),
  label: &str,
) {
  let body = b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
    xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
    <D:set><D:prop><C:p>stale</C:p></D:prop></D:set></D:propertyupdate>";
  let ans = commit.proppatch(world, &passed, (path, rev), (body, &BOUNDS));
  let text = String::from_utf8_lossy(&ans.body);
  assert_eq!(ans.status, expected.0, "{label}: {text}");
  assert!(
    text.contains(expected.1),
    "{label}: expected {} in {text}",
    expected.1
  );
}

/// Round-25 `R24-W1` (HTTP DAV `PROPPATCH` on `/` and cached directories must never drop
/// `X-SVN-Version-Name` / DeltaV v1 `CHECKOUT` base-revision checks): Do test (1) stale rev `1` on
/// root `/` (`409` / `160028`), (2) stale rev `1` on `/trunk` after child `MKCOL /trunk/child`
/// cached `/trunk` in `directories` (`409` / `160028`), (3) DeltaV v1 `check_out("/", 1)` followed
/// by `PROPPATCH` using `checked_out("/")` (`409` / `160028`), (4) future rev `99999` on `/` and
/// `/trunk` (`404` / `160006`), and (5) current rev `2` on `/` and `/trunk` after child `MKCOL`
/// (`207`).
#[test]
fn round25_r24_w1_dav_directory_proppatch_enforces_version_name_and_checkout_base() {
  let repo = r25_two_rev_dir_prop_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let begin = || {
    DavCommit::begin(
      setup(&repo),
      &world,
      &passed,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .expect("begin")
  };

  // (1) Stale root `/` PROPPATCH.
  let mut c_root = begin();
  assert_dir_proppatch_refused(
    &mut c_root,
    &world,
    "/",
    Some(1),
    (409, "160028"),
    "root stale",
  );

  // (2) Stale `/trunk` PROPPATCH after child MKCOL opened `/trunk` with base: None.
  let mut c_child = begin();
  assert_eq!(c_child.mkcol(&world, &passed, "/trunk/child").status, 201);
  assert_dir_proppatch_refused(
    &mut c_child,
    &world,
    "/trunk",
    Some(1),
    (409, "160028"),
    "non-root stale after child mkcol",
  );

  // (3) DeltaV v1 CHECKOUT !svn/ver/1/ + PROPPATCH !svn/wrk/.
  let mut c_v1 = begin();
  assert_eq!(c_v1.check_out("/", 1), Ok(()));
  let v1_rev = c_v1.checked_out("/");
  assert_dir_proppatch_refused(
    &mut c_v1,
    &world,
    "/",
    v1_rev,
    (409, "160028"),
    "v1 checkout stale",
  );

  // (4) Future rev 99999 on `/` and cached `/trunk`.
  let mut c_fut_root = begin();
  assert_dir_proppatch_refused(
    &mut c_fut_root,
    &world,
    "/",
    Some(99_999),
    (404, "160006"),
    "future root",
  );
  let mut c_fut_dir = begin();
  assert_eq!(c_fut_dir.mkcol(&world, &passed, "/trunk/sub").status, 201);
  assert_dir_proppatch_refused(
    &mut c_fut_dir,
    &world,
    "/trunk",
    Some(99_999),
    (404, "160006"),
    "future cached dir",
  );

  // (5) Positive control: current rev 2 on `/` and cached `/trunk` succeeds with 207.
  let mut c_ok = begin();
  assert_eq!(c_ok.mkcol(&world, &passed, "/trunk/ok").status, 201);
  let body = b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
    xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
    <D:set><D:prop><C:p>v3</C:p></D:prop></D:set></D:propertyupdate>";
  assert_eq!(
    c_ok
      .proppatch(&world, &passed, ("/trunk", Some(2)), (body, &BOUNDS))
      .status,
    207
  );
  assert_eq!(
    c_ok
      .proppatch(&world, &passed, ("/", Some(2)), (body, &BOUNDS))
      .status,
    207
  );
}

/// Round-25 `R24-W3` (`DavCommit::begin` refuses oversized initial metadata with HTTP `413` /
/// `210009`, while starting revprops inside `meta_room` never starve `PUT` text chunks or node
/// `PROPPATCH` within `setup.room`): Do (1) begin a `DavCommit` whose initial `svn:log` exceeds
/// `setup.room` and assert HTTP `413` / `210009`; (2) begin a `DavCommit` with `room = 256 KiB`
/// and a `200 KiB` `svn:log`, then apply a `200 KiB` `PROPPATCH` on `/pub/ok.txt` AND a `100 KiB`
/// svndiff `PUT` chunk without hitting `413`.
#[test]
fn round25_r24_w3_dav_begin_refuses_initial_meta_overflow_and_separates_text_room() {
  let repo = seeded_secret_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };

  // (1) Initial svn:log exceeding setup.room must refuse immediately at begin with 413 / 210009.
  let mut over = setup(&repo);
  over.room = 64;
  over.revision_properties = vec![
    (b"svn:author".to_vec(), b"alice".to_vec()),
    (b"svn:log".to_vec(), vec![b'z'; 128]),
  ];
  let refused = DavCommit::begin(
    over,
    &world,
    &passed,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect_err("initial metadata past room must be refused at begin");
  assert_eq!(refused.status, 413);
  assert!(String::from_utf8_lossy(&refused.body).contains("errcode=\"210009\""));

  // (2) 200 KiB svn:log inside 256 KiB room must NOT starve a 192 KiB PUT or 180 KiB node PROPPATCH.
  let mut ok_setup = setup(&repo);
  ok_setup.room = 256 * 1024;
  ok_setup.revision_properties = vec![
    (b"svn:author".to_vec(), b"alice".to_vec()),
    (b"svn:log".to_vec(), vec![b'l'; 200 * 1024]),
  ];
  let mut commit = DavCommit::begin(
    ok_setup,
    &world,
    &passed,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin with 200 KiB log in 256 KiB room");
  let mut enc = crate::svndiff::Encoder::new(crate::svndiff::Version::Zero);
  let mut put_body = enc.header().to_vec();
  for _ in 0..2 {
    let chunk = vec![b'x'; 96 * 1024];
    enc
      .window(
        &crate::svndiff::Window {
          source_offset: 0,
          source_len: 0,
          target_len: 96 * 1024,
          instructions: vec![crate::svndiff::Instruction::New { length: 96 * 1024 }],
          new_data: chunk,
        },
        crate::svndiff::Compression::Stored,
        &mut put_body,
      )
      .expect("encode svndiff");
  }
  let put = Put {
    body: &put_body,
    base_md5: None,
    result_md5: None,
    version_name: None,
  };
  let put_ans = commit.put(&world, &passed, "/pub/big.txt", &put);
  assert_eq!(
    put_ans.status,
    201,
    "200 KiB svn:log must not starve 192 KiB PUT: {}",
    String::from_utf8_lossy(&put_ans.body)
  );
  let big_prop = format!(
    "<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
     xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
     <D:set><D:prop><C:meta>{}</C:meta></D:prop></D:set></D:propertyupdate>",
    "p".repeat(180 * 1024)
  );
  let patched = commit.proppatch(
    &world,
    &passed,
    ("/pub/ok.txt", Some(1)),
    (big_prop.as_bytes(), &BOUNDS),
  );
  assert_eq!(
    patched.status,
    207,
    "200 KiB svn:log must not starve 180 KiB node PROPPATCH: {}",
    String::from_utf8_lossy(&patched.body)
  );
}

/// Round-26 `R25-W-N2` (`DavCommit::change_properties` on a newly `PUT` file still enforces
/// `rev <= world.index.youngest()`, returning `404`/`160006` for future revisions while allowing
/// `None` and valid `rev <= youngest`): Do `PUT /trunk/fresh.txt` then `PROPPATCH` with
/// `Some(99_999)` (expect `404`/`160006`), `None` (expect `207`), and `Some(youngest)` (expect
/// `207`).
#[test]
fn round26_r25_w_n2_added_file_proppatch_rejects_future_revision() {
  let repo = r25_two_rev_dir_prop_repo();
  let world = World {
    index: repo.index(),
    green: &repo,
    locks: repo.locks(),
  };
  let mut enc = crate::svndiff::Encoder::new(crate::svndiff::Version::Zero);
  let mut put_body = enc.header().to_vec();
  enc
    .window(
      &crate::svndiff::Window {
        source_offset: 0,
        source_len: 0,
        target_len: 5,
        instructions: vec![crate::svndiff::Instruction::New { length: 5 }],
        new_data: b"hello".to_vec(),
      },
      crate::svndiff::Compression::Stored,
      &mut put_body,
    )
    .expect("encode svndiff");
  let put_fresh = |commit: &mut DavCommit| {
    let put = Put {
      body: &put_body,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    let res = commit.put(&world, &passed, "/trunk/fresh.txt", &put);
    assert_eq!(
      res.status,
      201,
      "PUT fresh file failed: {}",
      String::from_utf8_lossy(&res.body)
    );
  };
  let body = b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" \
    xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
    <D:set><D:prop><C:p>v</C:p></D:prop></D:set></D:propertyupdate>";

  let mut c_future = DavCommit::begin(
    setup(&repo),
    &world,
    &passed,
    Box::new(crate::commit::drive::HeldTexts::new()),
  )
  .expect("begin");
  put_fresh(&mut c_future);
  let ans = c_future.proppatch(
    &world,
    &passed,
    ("/trunk/fresh.txt", Some(99_999)),
    (body, &BOUNDS),
  );
  let text = String::from_utf8_lossy(&ans.body);
  assert_eq!(ans.status, 404, "future rev on added file: {text}");
  assert!(text.contains("160006"), "expected E160006 in {text}");

  for ok_rev in [None, Some(repo.index().youngest())] {
    let mut c_ok = DavCommit::begin(
      setup(&repo),
      &world,
      &passed,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .expect("begin");
    put_fresh(&mut c_ok);
    let ok = c_ok.proppatch(
      &world,
      &passed,
      ("/trunk/fresh.txt", ok_rev),
      (body, &BOUNDS),
    );
    assert_eq!(
      ok.status,
      207,
      "added file PROPPATCH rev={ok_rev:?}: {}",
      String::from_utf8_lossy(&ok.body)
    );
  }
}
