//! A-724 piece 5's tests (§4.17.5 "Giant repositories"): content homed by its identity across a node's shards.

use slates_db::register::rendezvous_ranked_by_key;
use slates_vcs::ContentId;

use super::{HOMED, LET_GO, home_of, keep_region_at_home, let_go_region_at_home, read};

/// Shape: the windows the spread test homes: enough that every one of four shards is some window's home with
/// overwhelming probability (each misses all with probability (3/4)^64, about 1e-8).
const WINDOWS: usize = 64;

/// The `index`th test window: distinct bytes, well within a window.
fn window(index: usize) -> Vec<u8> {
  format!("window {index} of a monorepo's cold content\n").into_bytes()
}

/// A-724 piece 5. Do: rank four shards for many identities, and the same four renumbered, as a successor's start numbers
/// them. Expect: each identity's home the shard at the head of the one rendezvous ranking every placement uses, over the
/// shards' places (their partitions); the same place whatever the shards' ids (w-hg, 2026-11-26: ranked by id, an
/// in-process successor numbered 1 and 3 where its predecessor had 0 and 2 read its homed objects as held nowhere);
/// every shard some identity's home; none for no shards.
#[test]
fn an_identitys_home_is_the_head_of_the_one_rendezvous_ranking_and_homes_spread() {
  let shards = [3u16, 5, 8, 13];
  let renumbered = [1u16, 2, 4, 9];
  let mut used = std::collections::BTreeSet::new();
  for index in 0..WINDOWS {
    let identity = ContentId::of(&window(index));
    let home = home_of(&shards, &identity).unwrap();
    let ranked = rendezvous_ranked_by_key(&[0, 1, 2, 3], &identity.0);
    assert_eq!(home, shards[usize::try_from(ranked[0]).unwrap()]);
    // The same partition, whatever ids the node's shards were given at this start.
    let place = |shards: &[u16], home| shards.iter().position(|shard| *shard == home);
    assert_eq!(
      place(&shards, home),
      place(&renumbered, home_of(&renumbered, &identity).unwrap())
    );
    used.insert(home);
  }
  assert_eq!(used.len(), shards.len(), "every shard homes something");
  assert_eq!(home_of(&[], &ContentId::of(b"x")), None);
}

/// A-724 piece 5, homed for the region (main 01a20182's ruling of 2026-11-22 21:15: what a home keeps it keeps for the
/// region, the single-window homing gone). Do: on a four-shard daemon, from the first shard, keep many windows for the
/// region at their homes (one twice), read each back, let each go, and keep an object past a window. Expect: each window
/// kept on its home and only there, the homes spread over the shards; each read back whole from its home; a window
/// kept twice for the region held once (the region's offers are idempotent), freed at its let-go and refused a second;
/// every window freed after its let-go; the object past a window kept under its BLAKE3 and let go.
#[test]
fn windows_are_homed_read_and_let_go_at_their_identitys_shard() {
  let daemon = crate::daemon::audit_daemon_of(4);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let shards = state.shards.clone();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let mut outcome: Vec<String> = Vec::new();
      let mut homes = std::collections::BTreeSet::new();
      for index in 0..WINDOWS {
        let bytes = window(index);
        let homed = keep_region_at_home(
          origin,
          &shards,
          (bytes.clone(), vec![super::TEST_OWNER]),
          budget,
        )
        .await;
        let Ok((identity, _)) = homed else {
          outcome.push(format!("window {index} not homed: {homed:?}"));
          continue;
        };
        homes.insert(home_of(&shards, &identity));
        if read(origin, &shards, identity, budget).await != Ok(bytes) {
          outcome.push(format!("window {index} not read back"));
        }
      }
      if homes.len() < 2 {
        outcome.push(format!("homes did not spread: {homes:?}"));
      }
      let twice = window(0);
      let identity = ContentId::of(&twice);
      let _ = keep_region_at_home(
        origin,
        &shards,
        (twice.clone(), vec![super::TEST_OWNER]),
        budget,
      )
      .await;
      for index in 0..WINDOWS {
        let identity = ContentId::of(&window(index));
        if let_go_region_at_home(origin, &shards, identity, Some(super::TEST_OWNER), budget)
          .await
          .is_err()
        {
          outcome.push(format!("window {index} not let go"));
        }
      }
      if read(origin, &shards, identity, budget).await.is_ok() {
        outcome.push("a window kept twice for the region outlived its one let-go".to_owned());
      }
      if let_go_region_at_home(origin, &shards, identity, Some(super::TEST_OWNER), budget)
        .await
        .is_ok()
      {
        outcome.push("a window kept twice for the region let go a second time".to_owned());
      }
      for index in 0..WINDOWS {
        if read(origin, &shards, ContentId::of(&window(index)), budget)
          .await
          .is_ok()
        {
          outcome.push(format!("window {index} kept after its last let-go"));
        }
      }
      let past =
        vec![
          7u8;
          crate::state::with_state(|state| state.store.content.chunk_bytes()).unwrap_or(0) + 1
        ];
      // An object past a window is homed whole under the BLAKE3 of its bytes (the identity rule), each home cutting its
      // own windows; let go again, as the windows were.
      let identity = ContentId::of(&past);
      match keep_region_at_home(origin, &shards, (past, vec![super::TEST_OWNER]), budget).await {
        Ok((homed, _)) if homed == identity => {}
        other => outcome.push(format!(
          "an object past a window not homed by its BLAKE3: {other:?}"
        )),
      }
      if let_go_region_at_home(origin, &shards, identity, Some(super::TEST_OWNER), budget)
        .await
        .is_err()
      {
        outcome.push("the object past a window not let go".to_owned());
      }
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = answered.recv();
  let homed: u64 = (0..4)
    .map(|partition| {
      crate::daemon::observe_at(&daemon, partition, |state| {
        (
          state.refusals.get(HOMED).copied().unwrap_or(0),
          state.refusals.get(LET_GO).copied().unwrap_or(0),
        )
      })
    })
    .map(|(homed, let_go)| {
      assert_eq!(homed, let_go, "each shard let go what it homed");
      homed
    })
    .sum();
  daemon.stop();
  let outcome = outcome.expect("the shards answered");
  assert!(outcome.is_empty(), "{outcome:#?}");
  assert_eq!(
    homed,
    u64::try_from(WINDOWS + 1).unwrap(),
    "every window kept at a home once (a second offer held nothing more), and the object past a window once"
  );
}

/// A-724 piece 5 with A-727's barrier (main's ruling: durable at its homes before any record names it). Do: on a
/// two-shard daemon, from the first shard home a window on the other, wait for its ticket while the home has published
/// nothing, then have the home begin and publish the image of the ticket's generation. Expect: the ticket names the
/// home and the first image after those begun; the wait still waiting until the publication and answering true after
/// it; a ticket of an older generation answering at once; and a wait whose image never comes answering false within its
/// budget.
#[test]
fn a_homed_windows_ticket_is_published_only_once_its_homes_image_is() {
  use super::{HomeTicket, image_begun, image_published, published};
  let daemon = crate::daemon::audit_daemon_of(2);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let other = state
      .shards
      .iter()
      .copied()
      .find(|shard| *shard != origin)
      .unwrap();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let mut outcome: Vec<String> = Vec::new();
      // Find a window homed on the other shard.
      let shards = [origin, other];
      let bytes = (0..)
        .map(window)
        .find(|bytes| home_of(&shards, &ContentId::of(bytes)) == Some(other))
        .unwrap();
      let (_, ticket) =
        keep_region_at_home(origin, &shards, (bytes, vec![super::TEST_OWNER]), budget)
          .await
          .unwrap();
      if ticket.shard != other {
        outcome.push(format!(
          "the ticket names {} not the home {other}",
          ticket.shard
        ));
      }
      // The home begins an image before the ticket's generation and publishes it: the ticket is not yet durable.
      let generation = ticket.generation;
      let _ = crate::xshard::call_in_shard_time(
        origin,
        other,
        move |_| {
          image_begun(generation.saturating_sub(1));
          image_published(generation.saturating_sub(1));
        },
        budget,
      )
      .await;
      // Nothing else publishes on a schedule, so the ticket's wait publishes its home itself (group commit): durable
      // only once an image of its generation is published there.
      let short = budget / 50;
      if published(origin, ticket, short).await
        && !home_published(origin, other, generation, budget).await
      {
        outcome.push("a ticket answered durable before its image was published".to_owned());
      }
      // The publication comes from another task while this one waits on the ticket.
      let publisher = slates_rt::futures::spawn(async move {
        let _ = crate::xshard::call_in_shard_time(
          origin,
          other,
          move |_| {
            image_begun(generation);
            image_published(generation);
          },
          budget,
        )
        .await;
      })
      .unwrap();
      slates_rt::futures::detach(publisher).unwrap();
      if !published(origin, ticket, budget).await {
        outcome.push("a ticket's wait did not end at its image's publication".to_owned());
      }
      let older = HomeTicket {
        shard: other,
        generation: generation.saturating_sub(1),
      };
      if !published(origin, older, short).await {
        outcome.push("an older ticket did not answer at once".to_owned());
      }
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = answered.recv();
  daemon.stop();
  let outcome = outcome.expect("the shards answered");
  assert!(outcome.is_empty(), "{outcome:#?}");
}

/// Home wire 0x87 (main 01a20182's order of 2026-11-26 after r42: a homed object's put waited for its remote home's image,
/// once an object). Do: on a two-shard daemon, the region's one member at f = 0 (so every window's home), serve eight
/// puts from the region asked at once (`durable` false); then one barrier naming the tickets they answered, each home
/// shard's latest. Expect: each put answered `Kept` at once with its home shard's place, no publication made for any of
/// them (`vcs_store.homes.published_for_ticket` unmoved); the barrier answered `Published` with all its tickets, the
/// publications its home shards' alone, at most two. Red before 0x87: each put waited for its own home's publication.
#[test]
fn puts_asked_at_once_are_kept_unpublished_and_one_barrier_a_home_publishes_them() {
  use super::{HOME_PUBLISHED, serve_remote};
  use slates_cluster::homes::{HomeMessage, HomeOutcome};
  let daemon = crate::daemon::audit_daemon_of(2);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let local = state.fleet.host();
    let shards = state.shards.clone();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let published = || {
        let shards = shards.clone();
        async move {
          let mut total = 0u64;
          for shard in shards {
            total += crate::xshard::call_in_shard_time(
              origin,
              shard,
              |state| state.refusals.get(HOME_PUBLISHED).copied().unwrap_or(0),
              budget,
            )
            .await
            .unwrap_or(0);
          }
          total
        }
      };
      let before = published().await;
      let mut latest: std::collections::BTreeMap<u16, u64> = std::collections::BTreeMap::new();
      let mut unkept = Vec::new();
      for index in 0..8 {
        let bytes = window(index);
        let put = HomeMessage::Put {
          identity: ContentId::of(&bytes).0,
          configuration: 0,
          owners: vec![super::TEST_OWNER],
          durable: false,
          bytes,
        }
        .encode();
        match HomeMessage::decode(&serve_remote((origin, local), &put, budget).await) {
          Ok(HomeMessage::Answer {
            outcome: HomeOutcome::Kept { place, generation },
            ..
          }) => {
            let at = latest.entry(place).or_insert(generation);
            *at = (*at).max(generation);
          }
          other => unkept.push(format!("{other:?}")),
        }
      }
      let after_puts = published().await;
      let tickets: Vec<(u16, u64)> = latest.into_iter().collect();
      let count = u64::try_from(tickets.len()).unwrap();
      let barrier = HomeMessage::Durable { tickets }.encode();
      let answer = HomeMessage::decode(&serve_remote((origin, local), &barrier, budget).await);
      let after_barrier = published().await;
      let _ = sent.send((
        unkept,
        after_puts - before,
        answer,
        count,
        after_barrier - after_puts,
      ));
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let (unkept, for_puts, answer, count, for_barrier) = answered.recv().unwrap();
  assert!(unkept.is_empty(), "each put kept at once: {unkept:?}");
  assert_eq!(for_puts, 0, "no publication made for a put asked at once");
  assert_eq!(
    answer,
    Ok(HomeMessage::Answer {
      identity: [0; 32],
      outcome: HomeOutcome::Published { published: count },
    }),
    "every ticket published"
  );
  assert!(
    (1..=2).contains(&for_barrier),
    "one publication a home shard: {for_barrier} for {count} tickets"
  );
}

/// A-724 piece 6's region half (main's ruling: a home acknowledges only once its image holds the window). Do: on a
/// two-shard daemon, the region's one member at f = 0 (so every window's home), serve a put from the region before the
/// home shard has published the image that holds it, then while that image is published; read it back; let it go; read
/// again; and put bytes under another name. Expect: no `Kept` before the image is published (`Unanswered` at the short
/// wait); `Kept` with the ticket's generation once it is; the bytes read back; one `LetGo` freeing the region's one hold (two puts
/// hold it once) and a second `NotHeld`; then the read `NotHeld`; and `Misnamed`.
#[test]
fn a_put_from_the_region_is_kept_on_its_home_shard_and_acknowledged_only_once_its_image_is_published()
 {
  use super::{home_of, image_begun, image_published, serve_remote};
  use slates_cluster::homes::{HomeMessage, HomeOutcome, HomeRefusal};
  let daemon = crate::daemon::audit_daemon_of(2);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let local = state.fleet.host();
    let shards = state.shards.clone();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let short = budget / 50;
      let mut outcome: Vec<String> = Vec::new();
      let bytes = window(7);
      let identity = ContentId::of(&bytes).0;
      let home = home_of(&shards, &ContentId(identity)).unwrap();
      let put = HomeMessage::Put {
        configuration: 0,
        owners: vec![super::TEST_OWNER],
        durable: true,
        identity,
        bytes: bytes.clone(),
      }
      .encode();
      // The put's wait publishes its home itself when nothing else has (group commit): kept only once an image of the
      // generation it names is published there.
      let before = HomeMessage::decode(&serve_remote((origin, local), &put, short).await);
      let durable = match &before {
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Kept { generation, .. },
          ..
        }) => home_published(origin, home, *generation, budget).await,
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Refused(HomeRefusal::Unanswered),
          ..
        }) => true,
        _ => false,
      };
      if !durable {
        outcome.push(format!(
          "acknowledged before its image was published: {before:?}"
        ));
      }
      // The home's barrier (A-727's, played here at a chosen step, no clock): the next image captures the content table
      // and is published, before the put is served again.
      let _ = crate::xshard::call_in_shard_time(
        origin,
        home,
        move |_| {
          let generation = super::ticket_here(home).generation;
          image_begun(generation);
          image_published(generation);
        },
        budget,
      )
      .await;
      // Kept again, held once more, under a ticket its home has published (A-870 F2: a cut's generation and the
      // publication's after it are two, so the ticket's number is not fixed here; that it is published is the rule).
      let again = HomeMessage::decode(&serve_remote((origin, local), &put, budget).await);
      let published = match &again {
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Kept { generation, .. },
          ..
        }) => home_published(origin, home, *generation, budget).await,
        _ => false,
      };
      match again {
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Kept { .. },
          ..
        }) if published => {}
        other => outcome.push(format!("not kept once published: {other:?}")),
      }
      let read = HomeMessage::Read { identity }.encode();
      match HomeMessage::decode(&serve_remote((origin, local), &read, budget).await) {
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Bytes(got),
          ..
        }) if got == bytes => {}
        other => outcome.push(format!("not read back: {other:?}")),
      }
      // The region holds a window once however often it was put (the healer's offers are idempotent): one let-go
      // frees it, and a second finds it no longer held for the region.
      let answer = HomeMessage::decode(
        &serve_remote(
          (origin, local),
          &HomeMessage::LetGo {
            identity,
            owner: Some(super::TEST_OWNER),
          }
          .encode(),
          budget,
        )
        .await,
      );
      if !matches!(
        answer,
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::LetGo,
          ..
        })
      ) {
        outcome.push(format!("not let go: {answer:?}"));
      }
      let again = HomeMessage::decode(
        &serve_remote(
          (origin, local),
          &HomeMessage::LetGo {
            identity,
            owner: Some(super::TEST_OWNER),
          }
          .encode(),
          budget,
        )
        .await,
      );
      if !matches!(
        again,
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Refused(HomeRefusal::NotHeld),
          ..
        })
      ) {
        outcome.push(format!("a second region let-go found a hold: {again:?}"));
      }
      let gone = HomeMessage::decode(&serve_remote((origin, local), &read, budget).await);
      if !matches!(
        gone,
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Refused(HomeRefusal::NotHeld),
          ..
        })
      ) {
        outcome.push(format!("read after its last let-go: {gone:?}"));
      }
      let misnamed = HomeMessage::Put {
        configuration: 0,
        owners: vec![super::TEST_OWNER],
        durable: true,
        identity,
        bytes: b"other bytes".to_vec(),
      }
      .encode();
      let refused = HomeMessage::decode(&serve_remote((origin, local), &misnamed, budget).await);
      if !matches!(
        refused,
        Ok(HomeMessage::Answer {
          outcome: HomeOutcome::Refused(HomeRefusal::Misnamed),
          ..
        })
      ) {
        outcome.push(format!("misnamed bytes kept: {refused:?}"));
      }
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = answered.recv();
  daemon.stop();
  let outcome = outcome.expect("the shards answered");
  assert!(outcome.is_empty(), "{outcome:#?}");
}

/// A-724 piece 6's healer, on one node. Do: hold windows for the region on a two-shard daemon whose region is this node
/// alone (f = 0), offering each twice, then run the healer's turn at the configuration. Expect: a region offer of a
/// window held already adds no hold; the healer finds every window homed here, offers nothing and lets nothing go
/// (laptop ≡ fleet: the same pass, nothing to move); one region let-go then frees each.
#[test]
fn the_healer_on_a_lone_node_moves_nothing_and_region_offers_are_idempotent() {
  use super::{
    HEAL_OFFERED, HEAL_RELEASED, heal_region, home_of, keep_for_region, let_go_for_region,
  };
  let daemon = crate::daemon::audit_daemon_of(2);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let shards = state.shards.clone();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let mut outcome: Vec<String> = Vec::new();
      for index in 0..8 {
        let bytes = window(index);
        let home = home_of(&shards, &ContentId::of(&bytes)).unwrap();
        let kept = crate::xshard::call_in_shard_time(
          origin,
          home,
          move |state| {
            let first = keep_for_region(state, &bytes, &[super::TEST_OWNER]).is_ok();
            let second = keep_for_region(state, &bytes, &[super::TEST_OWNER]).is_ok();
            let identity = ContentId::of(&bytes);
            let holders = state
              .vcs_stores
              .content
              .as_ref()
              .map_or(0, |content| content.holders(&identity));
            (first && second, holders)
          },
          budget,
        )
        .await;
        if kept != Some((true, 1)) {
          outcome.push(format!(
            "window {index}: region offers not idempotent: {kept:?}"
          ));
        }
      }
      heal_region(origin, &shards, crate::fleet::live_budget()).await;
      let counted = crate::state::with_state(|state| {
        (
          state.refusals.get(HEAL_OFFERED).copied().unwrap_or(0),
          state.refusals.get(HEAL_RELEASED).copied().unwrap_or(0),
        )
      });
      if counted != Some((0, 0)) {
        outcome.push(format!("a lone node's healer moved something: {counted:?}"));
      }
      for index in 0..8 {
        let identity = ContentId::of(&window(index));
        let home = home_of(&shards, &identity).unwrap();
        let freed = crate::xshard::call_in_shard_time(
          origin,
          home,
          move |state| {
            let first = let_go_for_region(state, &identity, Some(super::TEST_OWNER)).is_ok();
            let gone = !state
              .vcs_stores
              .content
              .as_ref()
              .is_some_and(|content| content.contains(&identity));
            (first, gone)
          },
          budget,
        )
        .await;
        if freed != Some((true, true)) {
          outcome.push(format!(
            "window {index} not freed by one region let-go: {freed:?}"
          ));
        }
      }
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = answered.recv();
  daemon.stop();
  let outcome = outcome.expect("the shards answered");
  assert!(outcome.is_empty(), "{outcome:#?}");
}

/// A-724 with A-727 a3, the barrier driven by the daemon's own publications. Do: keep a window on this shard (its
/// ticket); begin the encoder's cut with a turn, as a publication does, and commit a publication that carried the older
/// cut again; turn until the cut is encoded and commit one that carried it (`content_holder::image_committed`, A-870
/// piece 2 with F2); then keep a second. Expect: the first ticket not published before the publications nor after the
/// older cut's, published after the encoder's cut; the second's generation past it, so a window kept after a
/// publication waits for the next.
#[test]
fn a_committed_publication_publishes_the_tickets_of_windows_kept_before_it() {
  use super::{keep_here, published_here};
  crate::daemon::audit_on_shard(|state| {
    let (_, first) = keep_here(state, &window(1)).unwrap();
    assert!(
      !published_here(first.generation),
      "durable before any publication"
    );
    // A-870 piece 2: a publication that carried the committed cut again (a change not yet encoded) carried no window
    // kept since, so its ticket waits; one that carried the encoder's cut publishes it.
    let _ = crate::content_holder::image_turn(state);
    crate::content_holder::image_committed(state, false);
    assert!(
      !published_here(first.generation),
      "a publication that carried an older cut published the ticket"
    );
    // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    crate::content_holder::image_committed(state, true);
    assert!(
      published_here(first.generation),
      "a committed publication left its ticket unpublished"
    );
    let (_, second) = keep_here(state, &window(2)).unwrap();
    assert!(second.generation > first.generation);
    assert!(
      !published_here(second.generation),
      "a window kept after the publication counted durable"
    );
  });
}

/// A-724 piece 8c (main's ruling (ii): a record names its names only once they are durable at `f + 1` in the region).
/// Do: on a lone node (its own region, so it is the object's one home), home an object in the region with no publication
/// within a short budget, then again while a publication commits on its home shard. Expect: the first refused
/// `Unanswered` (never durable, so no record may name it); the second the object's BLAKE3, held for the region at its
/// home shard and counted.
#[test]
fn an_object_is_homed_in_the_region_only_once_its_homes_image_is_published() {
  use super::{HOMED_IN_REGION, home_in_region, publication_committed, region_held_here};
  let daemon = crate::daemon::audit_daemon_of(2);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let shards = state.shards.clone();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let mut outcome: Vec<String> = Vec::new();
      let bytes = window(7);
      let identity = ContentId::of(&bytes);
      let home = home_of(&shards, &identity).unwrap();
      let short = slates_cluster::CommitBudget::hard(budget / 50, (budget / 500).max(1));
      // Homed only once its home has published an image holding it: the wait publishes the home itself where nothing
      // else has, counted.
      if home_in_region(
        origin,
        &shards,
        (super::HomeSource::Bytes(bytes.clone()), super::TEST_OWNER),
        short,
      )
      .await
      .outcome
      .is_ok()
        && crate::xshard::call_in_shard_time(
          origin,
          home,
          |state| {
            state
              .refusals
              .get(super::HOME_PUBLISHED)
              .copied()
              .unwrap_or(0)
          },
          budget,
        )
        .await
        .unwrap_or(0)
          == 0
      {
        outcome.push("homed with no publication of its home".to_owned());
      }
      let publisher = slates_rt::futures::spawn(async move {
        let _ =
          crate::xshard::call_in_shard_time(origin, home, |_| publication_committed(), budget)
            .await;
      })
      .unwrap();
      slates_rt::futures::detach(publisher).unwrap();
      let full = slates_cluster::CommitBudget::hard(budget, (budget / 100).max(1));
      match home_in_region(
        origin,
        &shards,
        (super::HomeSource::Bytes(bytes), super::TEST_OWNER),
        full,
      )
      .await
      .outcome
      {
        Ok(homed) if homed == identity => {}
        other => outcome.push(format!("not homed after the publication: {other:?}")),
      }
      let held = crate::xshard::call_in_shard_time(origin, home, |_| region_held_here(), budget)
        .await
        .unwrap_or_default();
      if !held.contains(&identity) {
        outcome.push("not held for the region at its home".to_owned());
      }
      let counted =
        crate::state::with_state(|state| state.refusals.get(HOMED_IN_REGION).copied().unwrap_or(0))
          .unwrap_or(0);
      if counted == 0 {
        outcome.push("not counted".to_owned());
      }
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = answered.recv().unwrap();
  assert!(outcome.is_empty(), "{outcome:?}");
}

/// Whether shard `shard`'s image of `generation` is published, asked from shard `origin`.
async fn home_published(origin: u16, shard: u16, generation: u64, budget: u64) -> bool {
  crate::xshard::call_in_shard_time(
    origin,
    shard,
    move |_| super::published_here(generation),
    budget,
  )
  .await
  .unwrap_or(false)
}

/// A-724 piece 8c (main's ruling: across nodes the unit is the object keyed by the BLAKE3 of its bytes, each home
/// cutting its own windows). Do: home in the region an object three windows long, then read it back from the region.
/// Expect: homed under the BLAKE3 of its whole bytes (no window's identity), and read back byte for byte.
#[test]
fn an_object_longer_than_a_window_is_homed_and_read_back_by_its_blake3() {
  use super::{home_in_region, read_in_region};
  let daemon = crate::daemon::audit_daemon_of(2);
  let (sent, answered) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let shards = state.shards.clone();
    let window = state.store.content.chunk_bytes();
    let task = slates_rt::futures::spawn(async move {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let full = slates_cluster::CommitBudget::hard(budget, (budget / 100).max(1));
      let mut outcome: Vec<String> = Vec::new();
      let bytes: Vec<u8> = (0..window * 3 + 17)
        .map(|at| u8::try_from(at % 251).unwrap_or(0))
        .collect();
      let identity = ContentId::of(&bytes);
      match home_in_region(
        origin,
        &shards,
        (super::HomeSource::Bytes(bytes.clone()), super::TEST_OWNER),
        full,
      )
      .await
      .outcome
      {
        Ok(homed) if homed == identity => {}
        other => outcome.push(format!("not homed under its BLAKE3: {other:?}")),
      }
      match read_in_region(origin, &shards, identity, full).await {
        Some(read) if read == bytes => {}
        other => outcome.push(format!(
          "not read back whole: {:?} bytes",
          other.map(|read| read.len())
        )),
      }
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = answered.recv().unwrap();
  assert!(outcome.is_empty(), "{outcome:?}");
}

/// A-724 piece 8c and A-863, goal 93. Do: keep a two-window object for the region on its home
/// shard. Land a Mercurial file with the same first window and a second, independent file.
/// Expect: the independent file's window leaves RAM and the home still serves the whole object.
#[test]
fn a_region_object_remains_readable_when_a_landed_file_shares_its_first_window() {
  let daemon = crate::daemon::audit_daemon_of(2);
  let (shards, window) = crate::daemon::observe_first(&daemon, |state| {
    (state.shards.clone(), state.store.content.chunk_bytes())
  });
  let mut bytes = vec![0; window + 1];
  let shared_home = home_of(&shards, &ContentId::of(&bytes[..window])).unwrap();
  // Select two different homes with the daemon's own shard IDs and placement rule.
  let object_home = (u8::MIN..=u8::MAX)
    .find_map(|tail| {
      bytes[window] = tail;
      home_of(&shards, &ContentId::of(&bytes)).filter(|home| *home != shared_home)
    })
    .expect("a two-window object whose first window ranks on the other shard");
  let partition = shards
    .iter()
    .position(|shard| *shard == object_home)
    .unwrap();
  let independent = (u8::MIN..=u8::MAX)
    .map(|byte| [byte, byte])
    .find(|text| home_of(&shards, &ContentId::of(text)) == Some(shared_home))
    .expect("an independent file whose window may leave this shard");
  let (before, after, freed) = crate::daemon::observe_at(&daemon, partition, move |state| {
    let (object, _) = super::keep_for_region(state, &bytes, &[super::TEST_OWNER]).unwrap();
    let before = super::read_here(state, &object).as_deref() == Ok(bytes.as_slice());
    let files =
      crate::vcs_store::within_budget(state, (window + independent.len()) as u64, |stores| {
        let content = stores.content_mut().unwrap();
        [
          content.put_object(&bytes[..window]).unwrap(),
          content.put_object(&independent).unwrap(),
        ]
      });
    // As a segment lands, before its entry commits: no revision noted, so the pin is what keeps a shared window.
    let files = files.map(|bytes| slates_hg::filerev::FileContents {
      path: b"file".to_vec(),
      node: [0; 20],
      bytes,
      block: None,
    });
    crate::repository::hg_run::let_go_landed(state, None, &files);
    let after = super::read_here(state, &object).map(|read| read.len());
    let freed = state
      .refusals
      .get(crate::repository::hg_run::TEXT_BYTES_LET_GO)
      .copied()
      .unwrap_or(0);
    (before, after, freed)
  });
  daemon.stop();
  assert!(
    before,
    "the home served the complete object before the two file windows were released"
  );
  assert!(
    freed >= independent.len() as u64,
    "Mercurial released the independent file"
  );
  assert_eq!(
    after,
    Ok(window + 1),
    "the region's object must remain readable after the release of a shared window; {freed} bytes left RAM"
  );
}

/// Goal 93's hg bar (main 01a20182's ruling of 2026-11-22 21:15: a window is pinned only where its shard holds it for the
/// region, never where its identity ranks; arena-3's push peaked at 4,077 MiB with 75,440 texts pinned at their segments'
/// durability, about half of them a two-shard daemon's own by rank). Do: on a two-shard daemon, on one shard, hold an
/// object for the region and put a segment's file texts whose windows all rank on that shard; let them go as a segment
/// lands, before its entry commits (no revision noted). Expect: every text's window let go and none pinned, the bytes
/// counted; the region object still read whole from its home. Failing first: each text pinned by its rank, kept in RAM
/// until the push's commit.
#[test]
fn a_segments_texts_that_rank_on_their_shard_are_let_go_at_its_durability() {
  const TEXTS: u8 = 8;
  let daemon = crate::daemon::audit_daemon_of(2);
  let shards = crate::daemon::observe_first(&daemon, |state| state.shards.clone());
  let here = shards[0];
  // Texts that each rank on `here`, so the old rule pinned every one.
  let texts: Vec<Vec<u8>> = (0u32..)
    .map(|at| format!("a segment's text {at}\n").into_bytes())
    .filter(|text| home_of(&shards, &ContentId::of(text)) == Some(here))
    .take(usize::from(TEXTS))
    .collect();
  let region_object = b"an object the region holds here".to_vec();
  let (gone, pinned, freed, read) = crate::daemon::observe_at(&daemon, 0, move |state| {
    let (object, _) = super::keep_for_region(state, &region_object, &[super::TEST_OWNER]).unwrap();
    let need: u64 = texts.iter().map(|text| text.len() as u64).sum();
    let ids: Vec<ContentId> = crate::vcs_store::within_budget(state, need, |stores| {
      let content = stores.content_mut().unwrap();
      texts
        .iter()
        .map(|text| content.put_object(text).unwrap())
        .collect()
    });
    let files: Vec<slates_hg::filerev::FileContents> = ids
      .iter()
      .enumerate()
      .map(|(at, bytes)| slates_hg::filerev::FileContents {
        path: format!("f{at}").into_bytes(),
        node: [u8::try_from(at).unwrap(); 20],
        bytes: *bytes,
        block: None,
      })
      .collect();
    crate::repository::hg_run::let_go_landed(state, None, &files);
    let gone = state.vcs_stores.content().map_or(0, |content| {
      ids.iter().filter(|id| content.is_away(id)).count()
    });
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      gone,
      count(crate::repository::hg_run::TEXTS_PINNED),
      count(crate::repository::hg_run::TEXT_BYTES_LET_GO),
      super::read_here(state, &object),
    )
  });
  daemon.stop();
  assert_eq!(
    gone,
    usize::from(TEXTS),
    "every text's window let go at its segment's durability"
  );
  assert_eq!(pinned, 0, "none pinned by where its identity ranks");
  assert!(freed > 0, "the bytes let go counted");
  assert_eq!(
    read.as_deref(),
    Ok(b"an object the region holds here".as_slice()),
    "the region's object still read whole from its home"
  );
}

/// A-727 (d1a), owners (main 01a20182's rulings of 2026-11-23). Do: on one shard, keep an object for an attempt, again
/// for the same attempt, then for another repository's records; move the attempt's hold to its records; let each owner
/// go in turn. Expect: one content-store hold whatever the owners (retries flat); the owners each once; a move naming the
/// records, the attempt's let-go after it finding nothing; the object held until its last owner goes, then given back,
/// the store's holders as before the first keep.
#[test]
fn a_region_hold_is_kept_once_per_owner_and_goes_with_its_last_owner() {
  use slates_cluster::homes::HomeOwner;
  let outcome = crate::daemon::audit_on_shard(|state| {
    let attempt = HomeOwner::Attempt {
      repository: [1; 16],
      node: slates_db::HostId(1),
      process: 7,
      attempt: 1,
    };
    let records = HomeOwner::Record {
      repository: [1; 16],
    };
    let other = HomeOwner::Record {
      repository: [2; 16],
    };
    let bytes = b"an object two repositories home in the region".to_vec();
    let holders = |state: &crate::state::ShardState, identity| {
      state
        .vcs_stores
        .content()
        .map_or(0, |content| content.holders(identity))
    };
    let (identity, _) = super::keep_for_region(state, &bytes, &[attempt]).unwrap();
    let once = holders(state, &identity);
    let _ = super::keep_for_region(state, &bytes, &[attempt]).unwrap();
    let _ = super::keep_for_region(state, &bytes, &[other]).unwrap();
    let flat = holders(state, &identity) == once;
    let owners = super::region_owners(&identity);
    let moved = super::move_region_owner(&identity, (attempt, records)).is_ok();
    let after_move = super::region_owners(&identity);
    let stale = super::let_go_for_region(state, &identity, Some(attempt));
    let first = super::let_go_for_region(state, &identity, Some(records)).is_ok();
    let kept = super::region_holds_here(&identity);
    let last = super::let_go_for_region(state, &identity, Some(other)).is_ok();
    let gone = super::region_holds_here(&identity);
    (
      (once, flat),
      (owners, moved, after_move),
      (stale, first, kept, last, gone),
    )
  });
  let ((once, flat), (owners, moved, after_move), (stale, first, kept, last, gone)) = outcome;
  assert_eq!(once, 1, "one hold of the store's for the region");
  assert!(flat, "a retry and a second owner take no further hold");
  assert_eq!(owners.len(), 2, "two owners, each once: {owners:?}");
  assert!(moved, "the attempt's hold moved to its records");
  assert_eq!(
    after_move,
    vec![
      HomeOwner::Record {
        repository: [1; 16]
      },
      HomeOwner::Record {
        repository: [2; 16]
      },
    ],
    "the attempt's hold now its records'"
  );
  assert_eq!(
    stale,
    Err(super::HomeRefused::NotHeld),
    "the attempt holds nothing once moved"
  );
  assert!(first && kept == 1, "held while another owner remains");
  assert!(last && gone == 0, "given back with its last owner");
}

/// A-727 (d1a), the image. Do: on one shard, keep an object for two owners, take the shard's held image and read it
/// back as a restore does; then read an image holding a region hold of the retired ownerless kind. Expect: the hold and
/// both its owners read back; the retired kind refused typed (`HeldRefused::Retired`), never read as a hold of no owner.
#[test]
fn a_region_holds_owners_ride_the_image_and_the_ownerless_kind_is_refused() {
  use slates_cluster::homes::HomeOwner;
  let owners = [
    HomeOwner::Record {
      repository: [3; 16],
    },
    HomeOwner::Attempt {
      repository: [4; 16],
      node: slates_db::HostId(9),
      process: 11,
      attempt: 2,
    },
  ];
  let (identity, held, retired) = crate::daemon::audit_on_shard(move |state| {
    let (identity, _) =
      super::keep_for_region(state, b"an object held for two owners", &owners).unwrap();
    // The paged families copy the encoder's cut (A-870 piece 2): turned to its end first.
    crate::content_holder::image_drain(state);
    // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    let image = crate::content_holder::held_image(state);
    let held = crate::content_holder::split_held(&image).map(|held| held.region_holds);
    let retired =
      crate::content_holder::split_held(&[crate::content_holder::retired_region_hold_piece(
        &identity,
      )])
      .err();
    (identity, held, retired)
  });
  let mut expected = owners.to_vec();
  expected.sort();
  let held = held.expect("the image read back");
  let found = held
    .iter()
    .find(|(held, _)| *held == identity)
    .map(|(_, owners)| {
      let mut owners = owners.clone();
      owners.sort();
      owners
    });
  assert_eq!(found, Some(expected), "the hold and its owners read back");
  assert!(
    matches!(
      retired,
      Some(crate::content_holder::HeldRefused::Retired(14))
    ),
    "the ownerless kind refused typed: {retired:?}"
  );
}

/// A-727 (d1a), no mixed-version homing (main 01a20182's ruling of 2026-11-23: refused at once and typed, never left to
/// its sender's deadline). Do: serve a version-1 put (its kind byte first, no owner) from the region. Expect: answered at
/// once with a typed refusal of its version (`HomeRefusal::Version`), counted, nothing kept: its sender fails its homing
/// at once (a version-1 sender reads no version-2 answer, which fails its exchange as at once).
#[test]
fn a_home_message_of_another_version_is_refused_at_once_and_typed() {
  use slates_cluster::homes::{HomeMessage, HomeOutcome, HomeRefusal};
  let (answer, refused, held) = crate::test_store::run_on_first(
    &crate::daemon::audit_daemon(),
    || async {
      let mut first = vec![1u8];
      first.extend_from_slice(&[5; 32]);
      first.extend_from_slice(&3u32.to_le_bytes());
      first.extend_from_slice(b"abc");
      let (origin, local) =
        crate::state::with_state(|state| (state.shard, state.fleet.host())).unwrap();
      let answer =
        super::serve_remote((origin, local), &first, crate::daemon::LIVENESS_BUDGET_NS).await;
      let refused = crate::state::with_state(|state| {
        state
          .refusals
          .get(super::VERSION_REFUSED)
          .copied()
          .unwrap_or(0)
      });
      (answer, refused, super::region_held_here().len())
    },
    std::time::Duration::from_secs(60),
  );
  assert!(
    matches!(
      HomeMessage::decode(&answer),
      Ok(HomeMessage::Answer {
        outcome: HomeOutcome::Refused(HomeRefusal::Version),
        ..
      })
    ),
    "{answer:?}"
  );
  assert_eq!(refused, Some(1), "counted");
  assert_eq!(held, 0, "nothing kept");
}

/// A recovered region hold is taken only once the region's set can name it (main 01a20182's commit-2 list: a hold taken
/// first, then given back with its release's refusal dropped, could leave the store's count and the set apart). Do:
/// keep an object in a content store; borrow the region's set, as a step already holding it would; restore a region hold
/// of the object. Expect: the hold refused, the object's holders as before (no hold taken that the set could not name);
/// with the set free, the hold restored and counted in the store. Not driven red: a release of a hold just taken is
/// never refused, so the old order's dropped refusal cannot be met.
#[test]
fn a_region_hold_the_set_cannot_name_is_never_taken_in_the_store() {
  let mut content = slates_vcs::ContentStore::new(1 << 16, 1 << 8).unwrap();
  let object = content
    .put(b"an object a recovery holds for the region")
    .unwrap();
  let before = content.holders(&object);
  let holds = [(object, vec![super::TEST_OWNER])];
  let borrowed = super::REGION_HELD.with(|region| {
    let _named = region.borrow_mut();
    super::restore_region_holds(&mut content, &holds)
  });
  assert_eq!(
    borrowed,
    (0, vec![object]),
    "refused while the set is borrowed"
  );
  assert_eq!(content.holders(&object), before, "no hold taken unnamed");
  let free = super::restore_region_holds(&mut content, &holds);
  assert_eq!(free, (1, Vec::new()), "restored once the set is free");
  assert_eq!(content.holders(&object), before + 1, "held once more");
}

/// Main 01a20182's gate 7 (run 45398593779, release run 6: a push's pack homed short 0.9 ms after its body, never waiting
/// its homing's budget), w-shared agreeing the instrumentation in writing, 2026-11-24. Do: on an audit daemon's shard, wait
/// for its own image of a generation no publication will reach, so its ticket is stranded (not published and no image
/// owed). Expect: answered not durable at once, far inside the wait's budget, never left to run it out; counted
/// `vcs_store.homes.ticket_stranded` (and the branch logged), the counter that names this fast branch in a gate's log.
#[test]
fn a_stranded_tickets_wait_is_answered_not_durable_at_once_and_counted() {
  let budget = crate::daemon::LIVENESS_BUDGET_NS;
  let (answer, took_ns, stranded) = crate::test_store::run_on_first(
    &crate::daemon::audit_daemon(),
    move || async move {
      let shard = crate::state::with_state(|state| state.shard).unwrap();
      let ticket = super::HomeTicket {
        shard,
        generation: u64::MAX >> 1,
      };
      let began = slates_rt::futures::now_ns();
      let answer = super::published_within(shard, ticket, budget).await;
      let took_ns = slates_rt::futures::now_ns().saturating_sub(began);
      let stranded = crate::state::with_state(|state| {
        state
          .refusals
          .get(super::HOME_TICKET_STRANDED)
          .copied()
          .unwrap_or(0)
      })
      .unwrap_or(0);
      (answer, took_ns, stranded)
    },
    std::time::Duration::from_nanos(budget.saturating_mul(4)),
  );
  assert_eq!((answer, stranded), (Some(false), 1));
  assert!(
    took_ns < budget / 2,
    "answered at once, not at the budget: {took_ns} of {budget} ns"
  );
}

/// A-902's rule under A-912 (main 01a20182's ruling of 2026-11-24: a home behind its sender answers at once, never holding
/// the put). One node plays the home, its shard's configuration installed by the test. Do: install a configuration (one
/// past the node's own) that ranks every window at another member, then serve puts from the region:
/// (a) from a member carrying the next version;
/// (b) from a member this node's configuration does not name, at this node's own version;
/// (c) from a member carrying this node's own version;
/// (d) after installing the carried version, ranking this node (its only member), the put of (a) again.
/// Expect: (a) and (b) answered `Behind` with the installed version at once (within a tenth of the budget), counted
/// answered behind; (c) refused `NotAHome` at once, not counted; (d) kept. Red before A-912: (a) and (b) held for this
/// node's install (A-902's wait), answered only once it landed or the budget ran out.
#[test]
fn a_home_behind_its_senders_configuration_answers_behind_at_once_and_keeps_once_it_installs() {
  use slates_cluster::homes::{HomeMessage, HomeOutcome, HomeRefusal};
  let outcome = crate::test_store::run_on_first(
    &crate::daemon::audit_daemon_of(2),
    || async {
      let budget = crate::daemon::LIVENESS_BUDGET_NS;
      let mut outcome: Vec<String> = Vec::new();
      let Some((origin, local, own)) = crate::state::with_state(|state| {
        (
          state.shard,
          state.fleet.host(),
          state.fleet.configuration().clone(),
        )
      }) else {
        return vec!["no shard state".to_owned()];
      };
      let other = slates_db::HostId(local.0 ^ 1);
      let stranger = slates_db::HostId(local.0 ^ 2);
      let answered = || {
        crate::state::with_state(|state| {
          state
            .refusals
            .get(super::BEHIND_ANSWERED)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0)
      };
      let install = |version: u64, members: Vec<slates_db::HostId>| {
        let mut configuration = own.clone();
        configuration.version = version;
        let _ = crate::state::with_state(|state| {
          state.fleet.install_configuration(configuration, &members)
        });
      };
      let put = |index: usize, configuration: u64| {
        let bytes = window(1000 + index);
        HomeMessage::Put {
          identity: ContentId::of(&bytes).0,
          configuration,
          owners: vec![super::TEST_OWNER],
          durable: true,
          bytes,
        }
        .encode()
      };
      let outcome_of = |reply: &[u8]| match HomeMessage::decode(reply) {
        Ok(HomeMessage::Answer { outcome, .. }) => Some(outcome),
        _ => None,
      };
      let behind = own.version.saturating_add(1);
      let ahead = behind.saturating_add(1);
      install(behind, vec![other]);
      for (case, sender, carried) in [("(a)", other, ahead), ("(b)", stranger, behind)] {
        let before = answered();
        let began = slates_rt::futures::now_ns();
        let reply = super::serve_remote((origin, sender), &put(0, carried), budget).await;
        let took = slates_rt::futures::now_ns().saturating_sub(began);
        let got = outcome_of(&reply);
        if got != Some(HomeOutcome::Behind { installed: behind }) || took > budget / 10 {
          outcome.push(format!(
            "{case} not answered Behind at once: {got:?} in {took} ns"
          ));
        }
        if answered() != before + 1 {
          outcome.push(format!("{case} not counted answered behind"));
        }
      }
      let before = answered();
      let reply = super::serve_remote((origin, other), &put(2, behind), budget).await;
      if outcome_of(&reply) != Some(HomeOutcome::Refused(HomeRefusal::NotAHome))
        || answered() != before
      {
        outcome.push(format!(
          "(c) not refused NotAHome at once: {:?}",
          outcome_of(&reply)
        ));
      }
      install(ahead, vec![local]);
      let reply = super::serve_remote((origin, other), &put(0, ahead), budget).await;
      if !matches!(outcome_of(&reply), Some(HomeOutcome::Kept { .. })) {
        outcome.push(format!(
          "(d) not kept once installed: {:?}",
          outcome_of(&reply)
        ));
      }
      outcome
    },
    std::time::Duration::from_secs(60),
  );
  assert!(outcome.is_empty(), "{outcome:#?}");
}

/// Sums a shard counter named `name` across all `shards` of a running daemon.
async fn sum_counter(origin: u16, shards: &[u16], name: &'static str, budget: u64) -> u64 {
  let mut total = 0u64;
  for &shard in shards {
    total += crate::xshard::call_in_shard_time(
      origin,
      shard,
      move |state| state.refusals.get(name).copied().unwrap_or(0),
      budget,
    )
    .await
    .unwrap_or(0);
  }
  total
}

/// Sums `ContentCounters::prehashed_object_puts` across all `shards`.
async fn sum_prehashed_puts(origin: u16, shards: &[u16], budget: u64) -> u64 {
  let mut total = 0u64;
  for &shard in shards {
    total += crate::xshard::call_in_shard_time(
      origin,
      shard,
      |state| {
        state
          .vcs_stores
          .content()
          .map_or(0, |content| content.counters().prehashed_object_puts)
      },
      budget,
    )
    .await
    .unwrap_or(0);
  }
  total
}

/// Builds a deterministic multi-window payload of `len` bytes whose home shard among `shards` is
/// strictly different from `origin`.
fn multi_window_for_remote_shard(
  origin: u16,
  shards: &[u16],
  len: usize,
  start_seed: u8,
) -> Vec<u8> {
  for seed in start_seed..=u8::MAX {
    let mut bytes = vec![0u8; len];
    for (idx, slot) in bytes.iter_mut().enumerate() {
      *slot = seed.wrapping_add(u8::try_from(idx % 251).unwrap());
    }
    let id = ContentId::of(&bytes);
    if home_of(shards, &id).is_some_and(|home| home != origin) {
      return bytes;
    }
  }
  panic!("no payload hashed to a shard other than {origin}");
}

/// Runs the S5c1/S5c2 multi-shard homing check on a shard task and returns
/// `(all_ok, (zero_clone, prehashed_homes, carry_most, prehashed_puts, held_len))`.
async fn run_s5c_local_origin_checks(
  origin: u16,
  shards: Vec<u16>,
  window_bytes: usize,
) -> (bool, (u64, u64, u64, u64, u64)) {
  let budget = crate::fleet::homing_budget();
  let budget_ns = budget.max_deadline_ns();
  let len = window_bytes * 2 + 313;
  let payload = multi_window_for_remote_shard(origin, &shards, len, 1);
  let expected = payload.clone();
  let expected_id = ContentId::of(&expected);
  let original_ptr = payload.as_ptr() as usize;
  let homed = super::home_in_region(
    origin,
    &shards,
    (
      super::HomeSource::Hashed(slates_vcs::Hashed::of(payload)),
      super::TEST_OWNER,
    ),
    budget,
  )
  .await;
  let first_ok = homed.outcome == Ok(expected_id)
    && homed.bytes == expected
    && homed.bytes.as_ptr() as usize == original_ptr
    && read(origin, &shards, expected_id, budget_ns).await == Ok(expected);

  let held_payload = multi_window_for_remote_shard(origin, &shards, len, 64);
  let held_len = u64::try_from(held_payload.len()).unwrap();
  let held_id = crate::state::with_state(|state| {
    let window = state.store.content.chunk_bytes();
    let _ = state.vcs_stores.content_made(window);
    crate::vcs_store::within_budget(state, held_len, |stores| {
      stores
        .content_mut()
        .and_then(|content| content.put_object(&held_payload).ok())
    })
  })
  .flatten()
  .unwrap();
  let homed_held = super::home_in_region(
    origin,
    &shards,
    (
      super::HomeSource::Held(held_id, held_len),
      super::TEST_OWNER,
    ),
    budget,
  )
  .await;
  let second_ok = homed_held.outcome == Ok(held_id)
    && read(origin, &shards, held_id, budget_ns).await == Ok(held_payload);
  let zero_clone = sum_counter(origin, &shards, super::ZERO_CLONE_HOMED_BYTES, budget_ns).await;
  let prehashed_homes = sum_counter(
    origin,
    &shards,
    super::LOCAL_ORIGIN_PREHASHED_HOMES,
    budget_ns,
  )
  .await;
  let carry_most = sum_counter(origin, &shards, super::CARRY_BUFFER_MOST, budget_ns).await;
  let prehashed_puts = sum_prehashed_puts(origin, &shards, budget_ns).await;
  (
    first_ok && second_ok,
    (
      zero_clone,
      prehashed_homes,
      carry_most,
      prehashed_puts,
      held_len,
    ),
  )
}

/// S5c1 & S5c2: Do: on a 4-shard daemon, home a multi-window `HomeSource::Hashed(Vec<u8>)` whose
/// home shard is not `origin`, then put a second multi-window object into `origin`'s content store
/// and home it via `HomeSource::Held` to another shard. Expect: identical heap pointer returned
/// for `Hashed` (zero clone), bit-exact readback for both, `CARRY_BUFFER_MOST` bounded by 1× the
/// held payload (no 2× clone), and `ZERO_CLONE_HOMED_BYTES`, `LOCAL_ORIGIN_PREHASHED_HOMES`, and
/// `prehashed_object_puts` all moved.
#[test]
fn s5c1_s5c2_local_origin_prehashed_homing_moves_buffer_without_cloning_and_reads_back() {
  let daemon = crate::daemon::audit_daemon_of(4);
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let shards = state.shards.clone();
    let window_bytes = state.store.content.chunk_bytes();
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(run_s5c_local_origin_checks(origin, shards, window_bytes).await);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let (ok, (zero_clone, prehashed_homes, carry_most, prehashed_puts, held_len)) =
    got.recv().unwrap();
  daemon.stop();
  assert!(ok);
  assert!(zero_clone >= held_len * 2);
  assert_eq!(prehashed_homes, 2);
  assert!(
    carry_most <= held_len,
    "zero 2x clone: {carry_most} vs {held_len}"
  );
  assert!(prehashed_puts >= 2);
}

/// Sends `payload` under `claimed` via `HomeMessage::PutPart` to `serve_remote`, returning the
/// final decoded [`HomeOutcome`].
async fn serve_put_parts(
  (origin, sender): (u16, slates_db::HostId),
  claimed: [u8; 32],
  payload: &[u8],
  budget_ns: u64,
) -> Option<slates_cluster::homes::HomeOutcome> {
  use slates_cluster::homes::{HomeMessage, PART_BYTES};
  let part_size = usize::try_from(PART_BYTES).unwrap();
  let total = u64::try_from(payload.len()).unwrap();
  let mut last = None;
  for (idx, chunk) in payload.chunks(part_size).enumerate() {
    let offset = u64::try_from(idx * part_size).unwrap();
    let msg = HomeMessage::PutPart {
      identity: claimed,
      configuration: 0,
      owners: vec![super::TEST_OWNER],
      durable: true,
      total,
      offset,
      bytes: chunk.to_vec(),
    }
    .encode();
    let reply = super::serve_remote((origin, sender), &msg, budget_ns).await;
    last = match HomeMessage::decode(&reply) {
      Ok(HomeMessage::Answer { outcome, .. }) => Some(outcome),
      _ => None,
    };
  }
  last
}

/// Runs corrupted single-window + corrupted multi-window + valid multi-window remote `serve_remote`
/// checks on a 4-shard daemon.
async fn run_s5c2_remote_corruption_checks(
  (origin, local): (u16, slates_db::HostId),
  shards: Vec<u16>,
  window_bytes: usize,
) -> (bool, u64) {
  use slates_cluster::homes::{HomeMessage, HomeOutcome, HomeRefusal};
  let budget_ns = crate::daemon::LIVENESS_BUDGET_NS;
  let good_small = b"remote single-window payload".to_vec();
  let claimed_small = ContentId::of(&good_small);
  let mut bad_small = good_small;
  bad_small[0] ^= 0x01;
  let small_req = HomeMessage::Put {
    identity: claimed_small.0,
    configuration: 0,
    owners: vec![super::TEST_OWNER],
    durable: true,
    bytes: bad_small,
  }
  .encode();
  let small_reply = super::serve_remote((origin, local), &small_req, budget_ns).await;
  let small_ok = matches!(
    HomeMessage::decode(&small_reply),
    Ok(HomeMessage::Answer {
      outcome: HomeOutcome::Refused(HomeRefusal::Misnamed),
      ..
    })
  ) && read(origin, &shards, claimed_small, budget_ns)
    .await
    .is_err();

  let good_big = multi_window_for_remote_shard(origin, &shards, window_bytes * 2 + 199, 9);
  let claimed_big = ContentId::of(&good_big);
  let mut bad_big = good_big.clone();
  bad_big[window_bytes + 17] ^= 0x80;
  let bad_big_ok = serve_put_parts((origin, local), claimed_big.0, &bad_big, budget_ns).await
    == Some(HomeOutcome::Refused(HomeRefusal::Misnamed))
    && read(origin, &shards, claimed_big, budget_ns).await.is_err();

  let good_big_ok = matches!(
    serve_put_parts((origin, local), claimed_big.0, &good_big, budget_ns).await,
    Some(HomeOutcome::Kept { .. })
  ) && read(origin, &shards, claimed_big, budget_ns).await == Ok(good_big);
  let local_prehashed = sum_counter(
    origin,
    &shards,
    super::LOCAL_ORIGIN_PREHASHED_HOMES,
    budget_ns,
  )
  .await;
  (small_ok && bad_big_ok && good_big_ok, local_prehashed)
}

/// S5c2 remote boundary security: Do: on a 4-shard daemon, send a 1-bit-corrupted single-window
/// `Put` and a 1-bit-corrupted multi-window `PutPart` through `serve_remote`, then send the
/// uncorrupted multi-window `PutPart`. Expect: both corrupted remote puts are refused
/// `HomeRefusal::Misnamed` and stored nowhere, the valid multi-window remote put succeeds and
/// reads back bit-identically, and `LOCAL_ORIGIN_PREHASHED_HOMES` stays 0 across all shards.
#[test]
fn s5c2_remote_node_corrupted_bytes_are_hashed_and_refused_misnamed_never_prehashed() {
  let daemon = crate::daemon::audit_daemon_of(4);
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let local = state.fleet.host();
    let shards = state.shards.clone();
    let window_bytes = state.store.content.chunk_bytes();
    let task = slates_rt::futures::spawn(async move {
      let _ =
        sent.send(run_s5c2_remote_corruption_checks((origin, local), shards, window_bytes).await);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let (all_ok, local_prehashed) = got.recv().unwrap();
  daemon.stop();
  assert!(all_ok);
  assert_eq!(
    local_prehashed, 0,
    "remote inbound puts must never increment LOCAL_ORIGIN_PREHASHED_HOMES"
  );
}

/// Runs the S5e multi-shard parallel `blake3::hazmat` homing check on a shard task.
async fn run_s5e_parallel_homing_check(
  origin: u16,
  shards: Vec<u16>,
  window_bytes: usize,
) -> (bool, (u64, u64, u64, u64, u64)) {
  let budget = crate::fleet::homing_budget();
  let budget_ns = budget.max_deadline_ns();
  let payload = multi_window_for_remote_shard(origin, &shards, window_bytes * 4 + 137, 21);
  let original_ptr = payload.as_ptr() as usize;
  let expected = payload.clone();
  let oracle = ContentId(*blake3::hash(&expected).as_bytes());
  let homed = super::home_in_region(
    origin,
    &shards,
    (super::HomeSource::Bytes(payload), super::TEST_OWNER),
    budget,
  )
  .await;
  let read_back = read(origin, &shards, oracle, budget_ns).await;
  let parallel = sum_counter(origin, &shards, super::PARALLEL_HASHED_OBJECTS, budget_ns).await;
  let zero_clone = sum_counter(origin, &shards, super::ZERO_CLONE_HOMED_BYTES, budget_ns).await;
  let local_pre = sum_counter(
    origin,
    &shards,
    super::LOCAL_ORIGIN_PREHASHED_HOMES,
    budget_ns,
  )
  .await;
  let prehashed_puts = sum_prehashed_puts(origin, &shards, budget_ns).await;
  let len = u64::try_from(homed.bytes.len()).unwrap();
  (
    homed.outcome == Ok(oracle)
      && homed.bytes == expected
      && homed.bytes.as_ptr() as usize == original_ptr
      && read_back == Ok(expected),
    (parallel, zero_clone, local_pre, prehashed_puts, len),
  )
}

/// S5e multi-shard parallel BLAKE3: Do: on a 4-shard daemon, home a 5-window raw `HomeSource::Bytes`
/// payload (2 parallel waves + 1 in-place tail) across shards. Expect: bit-exact `blake3::hash`
/// identity, identical heap pointer returned (zero reallocation), exact readback, zero-clone bytes
/// counted, `PARALLEL_HASHED_OBJECTS >= 1`, `prehashed_object_puts >= 1`, and
/// `LOCAL_ORIGIN_PREHASHED_HOMES == 0` (since raw `HomeSource::Bytes` was passed).
#[test]
fn s5e_parallel_hazmat_homing_matches_blake3_and_counts_parallel_hashed_objects() {
  let daemon = crate::daemon::audit_daemon_of(4);
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let shards = state.shards.clone();
    let window_bytes = state.store.content.chunk_bytes();
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(run_s5e_parallel_homing_check(origin, shards, window_bytes).await);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let (ok, (parallel, zero_clone, local_pre, prehashed_puts, len)) = got.recv().unwrap();
  daemon.stop();
  assert!(ok);
  assert!(parallel >= 1);
  assert!(zero_clone >= len);
  assert_eq!(local_pre, 0);
  assert!(prehashed_puts >= 1);
}

/// Sends `payload` under `claimed` via `HomeMessage::PutPart` split at `part_size` bytes per part.
async fn serve_put_parts_sized(
  (origin, sender): (u16, slates_db::HostId),
  claimed: [u8; 32],
  payload: &[u8],
  part_size: usize,
  budget_ns: u64,
) -> Option<slates_cluster::homes::HomeOutcome> {
  use slates_cluster::homes::HomeMessage;
  let total = u64::try_from(payload.len()).unwrap();
  let mut last = None;
  for (idx, chunk) in payload.chunks(part_size).enumerate() {
    let offset = u64::try_from(idx * part_size).unwrap();
    let msg = HomeMessage::PutPart {
      identity: claimed,
      configuration: 0,
      owners: vec![super::TEST_OWNER],
      durable: true,
      total,
      offset,
      bytes: chunk.to_vec(),
    }
    .encode();
    let reply = super::serve_remote((origin, sender), &msg, budget_ns).await;
    last = match HomeMessage::decode(&reply) {
      Ok(HomeMessage::Answer { outcome, .. }) => Some(outcome),
      _ => None,
    };
  }
  last
}

/// Verifies one non-aligned `PutPart` length: corrupted tail refused `Misnamed`, valid stream kept
/// and read back bit-identically.
async fn check_non_aligned_put_part_len(
  (origin, local): (u16, slates_db::HostId),
  shards: &[u16],
  (len, part_size, seed): (usize, usize, u8),
  budget_ns: u64,
) -> bool {
  use slates_cluster::homes::{HomeOutcome, HomeRefusal};
  let payload = multi_window_for_remote_shard(origin, shards, len, seed);
  let oracle = ContentId(*blake3::hash(&payload).as_bytes());
  let mut bad = payload.clone();
  if let Some(last) = bad.last_mut() {
    *last ^= 0x40;
  }
  let bad_ok = serve_put_parts_sized((origin, local), oracle.0, &bad, part_size, budget_ns).await
    == Some(HomeOutcome::Refused(HomeRefusal::Misnamed))
    && read(origin, shards, oracle, budget_ns).await.is_err();
  let good_ok = matches!(
    serve_put_parts_sized((origin, local), oracle.0, &payload, part_size, budget_ns).await,
    Some(HomeOutcome::Kept { .. })
  ) && read(origin, shards, oracle, budget_ns).await == Ok(payload);
  bad_ok && good_ok
}

/// Verifies one single-frame `HomeMessage::Put` payload of `len` bytes through `serve_remote`.
async fn check_single_frame_put_len(
  (origin, local): (u16, slates_db::HostId),
  shards: &[u16],
  (len, seed): (usize, u8),
  budget_ns: u64,
) -> bool {
  use slates_cluster::homes::{HomeMessage, HomeOutcome};
  let payload = multi_window_for_remote_shard(origin, shards, len, seed);
  let oracle = ContentId(*blake3::hash(&payload).as_bytes());
  let req = HomeMessage::Put {
    identity: oracle.0,
    configuration: 0,
    owners: vec![super::TEST_OWNER],
    durable: true,
    bytes: payload.clone(),
  }
  .encode();
  let reply = super::serve_remote((origin, local), &req, budget_ns).await;
  matches!(
    HomeMessage::decode(&reply),
    Ok(HomeMessage::Answer {
      outcome: HomeOutcome::Kept { .. },
      ..
    })
  ) && read(origin, shards, oracle, budget_ns).await == Ok(payload)
}

/// Runs A-951 window-paced `PutPart` (non-aligned part sizes) and `Put` (2..=4 windows) checks on
/// a 4-shard daemon.
async fn run_a951_window_paced_remote_checks(
  (origin, local): (u16, slates_db::HostId),
  shards: Vec<u16>,
  window_bytes: usize,
) -> (bool, u64) {
  use slates_cluster::homes::PART_BYTES;
  let budget_ns = crate::daemon::LIVENESS_BUDGET_NS;
  let part_size = (window_bytes / 2).saturating_add(137);
  let lengths = [
    window_bytes - 13,
    window_bytes,
    window_bytes * 2,
    window_bytes * 3 + 17,
    window_bytes * 5 + 313,
  ];
  for (idx, &len) in lengths.iter().enumerate() {
    let seed = 40 + u8::try_from(idx).unwrap();
    if !check_non_aligned_put_part_len((origin, local), &shards, (len, part_size, seed), budget_ns)
      .await
    {
      return (false, 0);
    }
  }
  let max_put = usize::try_from(PART_BYTES).unwrap();
  for (idx, &len) in [window_bytes * 2, (window_bytes * 4).min(max_put)]
    .iter()
    .enumerate()
  {
    let seed = 90 + u8::try_from(idx).unwrap();
    if !check_single_frame_put_len((origin, local), &shards, (len, seed), budget_ns).await {
      return (false, 0);
    }
  }
  let parallel = sum_counter(origin, &shards, super::PARALLEL_HASHED_OBJECTS, budget_ns).await;
  (true, parallel)
}

/// A-951 (`s5-r1-claude` [P4]): Do: send single- and multi-window `PutPart` streams with
/// non-window-aligned part boundaries and multi-window `Put` frames through `serve_remote` on a
/// 4-shard daemon, plus check `parallel_wave_windows` bounds. Expect: exact `blake3::hash`
/// bit-identity and readback, `Misnamed` refusal on 1-bit tail corruption, `PARALLEL_HASHED_OBJECTS`
/// moved on multi-window puts, and transient waves strictly bounded below half the object.
#[test]
fn a951_window_paced_remote_put_parts_and_wave_bounds() {
  let w = blake3::CHUNK_LEN * 256;
  assert_eq!(super::parallel_wave_windows(1, 18, w), 0);
  assert_eq!(super::parallel_wave_windows(2, 18, w), 1);
  assert_eq!(super::parallel_wave_windows(4, 18, w), 2);
  assert_eq!(super::parallel_wave_windows(1240, 18, w), 18);
  assert_eq!(super::parallel_wave_windows(1240, 1, w), 0);
  assert_eq!(super::parallel_wave_windows(1240, 18, 3000), 0);

  let daemon = crate::daemon::audit_daemon_of(4);
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |state| {
    let origin = state.shard;
    let local = state.fleet.host();
    let shards = state.shards.clone();
    let window_bytes = state.store.content.chunk_bytes();
    let task = slates_rt::futures::spawn(async move {
      let _ =
        sent.send(run_a951_window_paced_remote_checks((origin, local), shards, window_bytes).await);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let (ok, parallel) = got.recv().unwrap();
  daemon.stop();
  assert!(ok);
  assert!(
    parallel >= 3,
    "expected multi-window PutPart payloads to trigger parallel window-paced hashing, got {parallel}"
  );
}
