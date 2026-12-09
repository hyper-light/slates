//! The platform socket seam (§4.10a, §4.6; the vorpal `mem/src/policy.rs` shape: paired `#[cfg]`
//! functions with identical signatures, so `udp` and `tcp` hold the async logic cfg-free and only the
//! syscalls differ). A [`Socket`] owns one non-blocking INET socket, a datagram or a stream one; the free
//! functions are the blocking-free primitives the two types drive, each returning [`Io`] so "not ready
//! yet" is a value the caller awaits on, never an error to classify.
//!
//! Both cross platforms. The fleet claims plane rides slates's owned QUIC dialect over the datagram socket
//! (`crates/transport`, `rustls::quic`), and the NFS servers, the MCP HTTP edge and the network export ride
//! the stream socket, so each runs wherever a daemon does (`docs/wip/platforms.md`: until 2026-10-26 the
//! stream half was Unix's alone, and every TCP service was missing on Windows).
//!
//! The Unix arm is `rustix` (the lint wall reserves `std::net`; the address types are `core::net`'s,
//! which `rustix::net` re-exports); the Windows arm is Winsock 2 (`windows-sys`). Both present one
//! surface, so the readiness-native drivers back either — kqueue/epoll on Unix, the AFD reactor
//! (`crate::afd`) on the IOCP driver.

// The public address types are `core::net`'s on every platform (rustix re-exports the same ones), so a
// caller names a bind address without depending on the socket backend.
pub(crate) use core::net::{Ipv4Addr, SocketAddrV4};

use crate::error::RtError;

/// The outcome of a non-blocking socket operation: completed, or a signal to await readiness/backpressure and retry.
pub(crate) enum Io<T> {
  /// The operation completed with this value.
  Ready(T),
  /// The socket is not ready (`EAGAIN`/`WSAEWOULDBLOCK`); await the edge through the driver.
  WouldBlock,
  /// The kernel is transiently short of socket buffers (`ENOBUFS`/`WSAENOBUFS`); yield/pause briefly
  /// so other tasks drain buffers and retry within the caller's deadline.
  NoBufs,
  /// The call was interrupted before doing anything (`EINTR`); retry at once.
  Interrupted,
}

// ============================================================================== the bytes a stream handed its kernel

/// Format: where Linux's `struct tcp_info` keeps `tcpi_bytes_acked`, a `__u64` in the kernel's byte order: after eight
/// one-byte fields, twenty-four `__u32`s and the two `__u64` pacing rates (`include/uapi/linux/tcp.h`, the same through
/// `tcpi_bytes_received` in v6.12 and mainline, read 2026-11-19).
const TCP_INFO_BYTES_ACKED_AT: usize = 120;

/// Format: the bytes of Linux's `struct tcp_info` read for `tcpi_bytes_acked`, through its end ([`TCP_INFO_BYTES_ACKED_AT`]
/// and its eight bytes). A kernel whose record is shorter (before Linux 4.1, which added the field) copies fewer, and
/// the read is refused.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const TCP_INFO_THROUGH_BYTES_ACKED: usize = 128;

/// `tcpi_bytes_acked` from the first [`TCP_INFO_THROUGH_BYTES_ACKED`] bytes of a Linux `struct tcp_info` (A-550).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn bytes_acked_in(info: &[u8; TCP_INFO_THROUGH_BYTES_ACKED]) -> Option<u64> {
  let word = info.get(TCP_INFO_BYTES_ACKED_AT..TCP_INFO_THROUGH_BYTES_ACKED)?;
  Some(u64::from_ne_bytes(
    <[u8; size_of::<u64>()]>::try_from(word).ok()?,
  ))
}

// ============================================================================== a connection's round trip, as its kernel measured it

/// Format: where Linux's `struct tcp_info` keeps `tcpi_rtt`, the smoothed round trip in microseconds, a `__u32` in the
/// kernel's byte order: after eight one-byte fields and fifteen `__u32`s (`include/uapi/linux/tcp.h`, unchanged from
/// 2.6 through mainline, read 2026-11-19).
const TCP_INFO_RTT_AT: usize = 68;

/// Format: the bytes of Linux's `struct tcp_info` read for `tcpi_rtt`, through its end ([`TCP_INFO_RTT_AT`] and its four
/// bytes).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const TCP_INFO_THROUGH_RTT: usize = 72;

/// Format: where macOS's `struct tcp_connection_info` keeps `tcpi_srtt`, the smoothed round trip in milliseconds, a
/// `u_int32_t` in the kernel's byte order: after four one-byte fields and ten `u_int32_t`s (xnu `bsd/netinet/tcp.h`).
const TCP_CONNECTION_INFO_SRTT_AT: usize = 44;

/// Format: the bytes of macOS's `struct tcp_connection_info` read for `tcpi_srtt`, through its end
/// ([`TCP_CONNECTION_INFO_SRTT_AT`] and its four bytes).
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
pub(crate) const TCP_CONNECTION_INFO_THROUGH_SRTT: usize = 48;

/// Format: the clock Linux measures `tcpi_rtt` with, and Windows `RttUs`: microseconds, in nanoseconds.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) const MICROSECOND_NS: u64 = 1_000;

/// Format: the clock macOS measures `tcpi_srtt` with: milliseconds (xnu's `TCP_RETRANSHZ`, 1000 a second), in
/// nanoseconds.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
const MILLISECOND_NS: u64 = 1_000_000;

/// The `u32` at `at` in `record`, in the kernel's byte order.
fn word_at(record: &[u8], at: usize) -> Option<u32> {
  let end = at.checked_add(size_of::<u32>())?;
  let word = record.get(at..end)?;
  Some(u32::from_ne_bytes(
    <[u8; size_of::<u32>()]>::try_from(word).ok()?,
  ))
}

/// The round trip in the first [`TCP_INFO_THROUGH_RTT`] bytes of a Linux `struct tcp_info`: `tcpi_rtt`, microseconds.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn linux_round_trip_in(
  info: &[u8; TCP_INFO_THROUGH_RTT],
) -> Option<crate::tcp::RoundTrip> {
  let micros = word_at(info, TCP_INFO_RTT_AT)?;
  Some(crate::tcp::RoundTrip {
    ns: u64::from(micros).saturating_mul(MICROSECOND_NS),
    resolution_ns: MICROSECOND_NS,
  })
}

/// Derived: binary doubling factor for probing the kernel socket buffer ceiling.
#[cfg(any(test, not(target_os = "linux")))]
const SOCKBUF_PROBE_STEP: usize = 2;

/// Derived: bit shift packing `cached_bound` (`u32`) into the high half of one `AtomicU64`
/// beside `cached_ceiling` (`u32`) in the low half.
#[cfg(any(test, not(target_os = "linux")))]
const SOCKBUF_CACHE_SHIFT: u32 = u32::BITS;

/// Format: Winsock `WSAENOBUFS` error code (`10055`, WinError.h / Microsoft Learn Winsock Error
/// Codes), shared by the cfg-free checked-length boundary helper so oversized buffer requests
/// refuse identically across unit tests on every host and Windows runtime calls.
#[cfg(any(test, windows))]
const WINSOCK_ENOBUFS: i32 = 10_055;

/// Converts a requested Winsock socket buffer size into the signed `i32` required by
/// `setsockopt`, refusing values above `i32::MAX` with `WSAENOBUFS` instead of silently clamping.
#[cfg(any(test, windows))]
fn checked_win_sockbuf_len(buffer_bytes: usize, call: &'static str) -> Result<i32, RtError> {
  i32::try_from(buffer_bytes).map_err(|_| RtError::DriverRefused {
    call,
    code: Some(WINSOCK_ENOBUFS),
  })
}

/// Cache-line-padded lock-free cache of `(cached_ceiling: u32, cached_bound: u32)` packed into one
/// `AtomicU64` so concurrent callers never contend, transient probe errors never latch `0`, and a
/// small first-caller `upper_bound` never poisons subsequent larger probes.
#[cfg(any(test, not(target_os = "linux")))]
#[repr(align(128))]
struct SockbufCeilingCache(std::sync::atomic::AtomicU64);

#[cfg(any(test, not(target_os = "linux")))]
impl SockbufCeilingCache {
  const fn new() -> Self {
    Self(std::sync::atomic::AtomicU64::new(0))
  }
}

/// Packs `(ceiling, bound)` into one `u64` (`bound` in high 32 bits, `ceiling` in low 32 bits).
#[cfg(any(test, not(target_os = "linux")))]
fn pack_sockbuf_cache(ceiling: u32, bound: u32) -> u64 {
  (u64::from(bound) << SOCKBUF_CACHE_SHIFT) | u64::from(ceiling)
}

/// Unpacks `(ceiling, bound)` from a `u64` produced by [`pack_sockbuf_cache`].
#[cfg(any(test, not(target_os = "linux")))]
fn unpack_sockbuf_cache(packed: u64) -> (u32, u32) {
  let ceiling = u32::try_from(packed & u64::from(u32::MAX)).unwrap_or(0);
  let bound = u32::try_from(packed >> SOCKBUF_CACHE_SHIFT).unwrap_or(0);
  (ceiling, bound)
}

/// Returns `true` when `candidate = (ceiling, bound)` strictly improves the cached socket buffer
/// ceiling `current`, preferring discovered true ceilings (`ceiling < bound`) over caller-capped
/// probes (`ceiling == bound`) and larger verified probe bounds so concurrent threads never regress
/// cached state.
#[cfg(any(test, not(target_os = "linux")))]
fn should_replace_sockbuf_cache(
  (cur_ceiling, cur_bound): (u32, u32),
  (new_ceiling, new_bound): (u32, u32),
) -> bool {
  if new_ceiling == 0 {
    return false;
  }
  if cur_ceiling == 0 {
    return true;
  }
  if cur_ceiling >= cur_bound {
    new_bound > cur_bound
  } else {
    new_ceiling > cur_ceiling || (new_ceiling == cur_ceiling && new_bound > cur_bound)
  }
}

/// Monotonically installs `candidate = (ceiling, bound)` into `cache` via lock-free CAS.
#[cfg(any(test, not(target_os = "linux")))]
fn store_sockbuf_ceiling(cache: &SockbufCeilingCache, mut cur_raw: u64, candidate: (u32, u32)) {
  use std::sync::atomic::Ordering;
  let next_raw = pack_sockbuf_cache(candidate.0, candidate.1);
  loop {
    if !should_replace_sockbuf_cache(unpack_sockbuf_cache(cur_raw), candidate) {
      return;
    }
    match cache
      .0
      .compare_exchange_weak(cur_raw, next_raw, Ordering::AcqRel, Ordering::Acquire)
    {
      Ok(_) => return,
      Err(observed) => cur_raw = observed,
    }
  }
}

/// Resolves a cached kernel socket buffer ceiling bounded by `upper_bound`, re-probing via `probe`
/// when empty or when a prior probe hit its caller cap below `upper_bound`, and never latching `0`
/// on transient probe failure.
#[cfg(any(test, not(target_os = "linux")))]
fn cached_sockbuf_ceiling(
  cache: &SockbufCeilingCache,
  upper_bound: usize,
  probe: impl FnOnce(usize) -> usize,
) -> usize {
  use std::sync::atomic::Ordering;
  let max_sockopt = usize::try_from(i32::MAX).unwrap_or(usize::MAX);
  let clamped_bound = upper_bound.min(max_sockopt);
  let Ok(req_bound) = u32::try_from(clamped_bound) else {
    return 0;
  };
  if req_bound == 0 {
    return 0;
  }
  let cur_raw = cache.0.load(Ordering::Acquire);
  let (cached_ceiling, cached_bound) = unpack_sockbuf_cache(cur_raw);
  if cached_ceiling > 0 && (cached_ceiling < cached_bound || req_bound <= cached_bound) {
    return usize::try_from(cached_ceiling.min(req_bound)).unwrap_or(0);
  }
  let probed = probe(clamped_bound).min(clamped_bound);
  let Ok(new_ceiling) = u32::try_from(probed) else {
    return 0;
  };
  if new_ceiling == 0 {
    return 0;
  }
  store_sockbuf_ceiling(cache, cur_raw, (new_ceiling, req_bound));
  usize::try_from(new_ceiling).unwrap_or(0)
}

/// Refines a bracketed kernel socket buffer ceiling `(lo, hi)` via bounded binary search down to
/// OS page granularity (`slates_machine::facts::Facts::page_bytes()`).
#[cfg(any(test, not(target_os = "linux")))]
fn refine_sockbuf_ceiling(
  mut lo: usize,
  mut hi: usize,
  try_set: &mut impl FnMut(usize) -> Option<usize>,
) -> usize {
  let page_bytes = usize::try_from(slates_machine::facts::Facts::page_bytes())
    .unwrap_or(1)
    .max(1);
  while hi.saturating_sub(lo) > page_bytes {
    let half = hi
      .saturating_sub(lo)
      .checked_div(SOCKBUF_PROBE_STEP)
      .unwrap_or(0);
    if half == 0 {
      break;
    }
    let mid = lo.saturating_add(half);
    if try_set(mid).is_some_and(|actual| actual >= mid) {
      lo = mid;
    } else {
      hi = mid;
    }
  }
  lo
}

/// Finds the largest kernel-accepted socket buffer size in `[initial, upper_bound]` via geometric
/// doubling followed by bounded binary search down to OS page granularity, capped by
/// `upper_bound.min(i32::MAX)` (`setsockopt` takes a signed `c_int`, and Winsock has no small
/// per-socket ceiling).
#[cfg(any(test, not(target_os = "linux")))]
fn probe_sockbuf_ceiling(
  initial: usize,
  upper_bound: usize,
  mut try_set: impl FnMut(usize) -> Option<usize>,
) -> usize {
  let limit = upper_bound.min(usize::try_from(i32::MAX).unwrap_or(usize::MAX));
  let mut best = initial.min(limit);
  if best == 0 || best == limit {
    return best;
  }
  let mut failed = None;
  while let Some(doubled) = best.checked_mul(SOCKBUF_PROBE_STEP) {
    let next = doubled.min(limit);
    if next <= best {
      break;
    }
    match try_set(next) {
      Some(actual) if actual >= next => {
        best = next;
        if best == limit {
          return best;
        }
      }
      _ => {
        failed = Some(next);
        break;
      }
    }
  }
  match failed {
    Some(hi) => refine_sockbuf_ceiling(best, hi, &mut try_set),
    None => best,
  }
}

/// The round trip in the first [`TCP_CONNECTION_INFO_THROUGH_SRTT`] bytes of a macOS `struct tcp_connection_info`:
/// `tcpi_srtt`, milliseconds.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
pub(crate) fn macos_round_trip_in(
  info: &[u8; TCP_CONNECTION_INFO_THROUGH_SRTT],
) -> Option<crate::tcp::RoundTrip> {
  let millis = word_at(info, TCP_CONNECTION_INFO_SRTT_AT)?;
  Some(crate::tcp::RoundTrip {
    ns: u64::from(millis).saturating_mul(MILLISECOND_NS),
    resolution_ns: MILLISECOND_NS,
  })
}

/// The bytes a stream's writers have handed its kernel since the connection was made, from the kernel's two counters
/// (A-550): the bytes acknowledged (`acked`; none where the kernel keeps no such count) and the bytes queued and not yet
/// acknowledged (`queued`). Their sum is the count only when both describe one instant, and they are read apart, so the
/// acknowledged count is read on both sides of the queue's reading and a round is kept only when the two agree: an
/// acknowledgement in between moves the count, and the queue was read on one side of it.
///
/// Nothing writes while this runs (the caller reads a stream no task sends on), so every byte acknowledged after the
/// first reading was outstanding at it, and a round that disagrees has seen at least one of them acknowledged. The
/// outstanding bytes at the first reading were at most those the first round's queue reading found plus those its two
/// count readings saw acknowledged, so the rounds end within that many: past it, a writer ran, and no instant was read.
/// That is refused, as is a count that falls (a reset connection's) and a sum past the counter's range.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn settle_handed(
  mut acked: impl FnMut() -> Result<Option<u64>, RtError>,
  mut queued: impl FnMut() -> Result<u64, RtError>,
) -> Result<Option<u64>, RtError> {
  let Some(mut before) = acked()? else {
    return Ok(None);
  };
  // The bytes that may still be acknowledged, learned in the first round that disagrees.
  let mut outstanding: Option<u64> = None;
  loop {
    let waiting = queued()?;
    let Some(after) = acked()? else {
      return Ok(None);
    };
    if after == before {
      return before
        .checked_add(waiting)
        .map(Some)
        .ok_or(RtError::DriverRefused {
          call: "the bytes handed: past the counter's range",
          code: None,
        });
    }
    let moved = after.checked_sub(before).ok_or(RtError::DriverRefused {
      call: "the bytes handed: the acknowledged count fell",
      code: None,
    })?;
    let left = outstanding.get_or_insert(waiting.saturating_add(moved));
    *left = left.checked_sub(moved).ok_or(RtError::DriverRefused {
      call: "the bytes handed: more acknowledged than was outstanding",
      code: None,
    })?;
    before = after;
  }
}

#[cfg(test)]
mod handed_tests {
  use super::{TCP_INFO_THROUGH_BYTES_ACKED, bytes_acked_in, settle_handed};
  use crate::error::RtError;

  /// A-550, golden vector: `tcpi_bytes_acked` is the eight bytes ending the 128 Linux's `struct tcp_info` is read for.
  /// Do: fill a record with 0xFF and put 0x0102_0304_0506_0708 at bytes 120..128 in native order. Expect that value; a
  /// read one word early or late would take 0xFF bytes into it.
  #[test]
  fn the_acknowledged_count_is_read_where_linux_keeps_it() {
    let mut info = [0xFFu8; TCP_INFO_THROUGH_BYTES_ACKED];
    let value: u64 = 0x0102_0304_0506_0708;
    for (slot, byte) in info[120..].iter_mut().zip(value.to_ne_bytes()) {
      *slot = byte;
    }
    assert_eq!(bytes_acked_in(&info), Some(value));
  }

  /// A kernel model for [`settle_handed`]: `written` bytes handed, `acked` of them acknowledged, and before each reading
  /// the next number of `arrivals` acknowledged (none once the script ends).
  struct Kernel {
    written: u64,
    acked: u64,
    arrivals: Vec<u64>,
    next: usize,
  }

  impl Kernel {
    fn arrive(&mut self) {
      let more = self.arrivals.get(self.next).copied().unwrap_or(0);
      self.next += 1;
      self.acked = (self.acked + more).min(self.written);
    }
  }

  /// Runs [`settle_handed`] over `kernel`, each reading preceded by its scripted acknowledgements.
  fn settle(kernel: Kernel) -> Result<Option<u64>, RtError> {
    let kernel = std::cell::RefCell::new(kernel);
    settle_handed(
      || {
        let mut kernel = kernel.borrow_mut();
        kernel.arrive();
        Ok(Some(kernel.acked))
      },
      || {
        let mut kernel = kernel.borrow_mut();
        kernel.arrive();
        Ok(kernel.written - kernel.acked)
      },
    )
  }

  /// Every way of acknowledging `outstanding` bytes over `readings` readings, as the number acknowledged before each.
  fn schedules(outstanding: u64, readings: usize) -> Vec<Vec<u64>> {
    if readings == 0 {
      return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for first in 0..=outstanding {
      for mut rest in schedules(outstanding - first, readings - 1) {
        rest.insert(0, first);
        all.push(rest);
      }
    }
    all
  }

  /// §4.6, A-113's Linux half, A-550: the count settles on the bytes handed however acknowledgements fall between its
  /// readings. Do: for every stream of 1,000 bytes handed with 0 to 4 of them outstanding, run the readings under every
  /// schedule of those acknowledgements arriving before any of the first nine readings. Expect exactly 1,000 every time.
  /// Read naively (the count and the queue once each), a schedule acknowledging bytes between the two reads 999 or less.
  #[test]
  fn the_bytes_handed_settle_however_acknowledgements_fall_between_the_readings() {
    let written = 1_000;
    let mut runs = 0;
    for outstanding in 0..=4 {
      for arrivals in schedules(outstanding, 9) {
        let kernel = Kernel {
          written,
          acked: written - outstanding,
          arrivals,
          next: 0,
        };
        assert_eq!(settle(kernel), Ok(Some(written)));
        runs += 1;
      }
    }
    assert!(runs > 700, "the schedules ran: {runs}");
  }

  /// A-550: what the count cannot settle on is refused, never guessed. Do: settle where the kernel keeps no acknowledged
  /// count; where the count falls; where a writer keeps adding bytes that are acknowledged as fast; and where the sum
  /// passes the counter. Expect none, then three refusals.
  #[test]
  fn a_count_that_cannot_settle_is_refused() {
    assert_eq!(settle_handed(|| Ok(None), || Ok(0)), Ok(None));
    let falling = std::cell::Cell::new(10);
    let fell = settle_handed(
      || {
        let now = falling.get();
        falling.set(now - 1);
        Ok(Some(now))
      },
      || Ok(0),
    );
    assert!(matches!(
      fell,
      Err(RtError::DriverRefused { code: None, .. })
    ));
    let racing = std::cell::Cell::new(0);
    let raced = settle_handed(
      || {
        let now = racing.get();
        racing.set(now + 5);
        Ok(Some(now))
      },
      || Ok(0),
    );
    assert!(matches!(
      raced,
      Err(RtError::DriverRefused { code: None, .. })
    ));
    let past = settle_handed(|| Ok(Some(u64::MAX)), || Ok(1));
    assert!(matches!(
      past,
      Err(RtError::DriverRefused { code: None, .. })
    ));
  }
}

#[cfg(test)]
mod round_trip_tests {
  use super::{
    TCP_CONNECTION_INFO_THROUGH_SRTT, TCP_INFO_THROUGH_RTT, linux_round_trip_in,
    macos_round_trip_in,
  };
  use crate::tcp::RoundTrip;

  /// A-625 part 2, golden vectors: Linux keeps `tcpi_rtt` (microseconds) in bytes 68..72 of `struct tcp_info`, macOS
  /// `tcpi_srtt` (milliseconds) in bytes 44..48 of `struct tcp_connection_info`. Do: fill each record with 0xFF and put a
  /// round trip in native order where its kernel keeps it. Expect it read in nanoseconds with its clock's resolution; a
  /// read one word early or late would take 0xFF bytes into it.
  #[test]
  fn each_kernels_round_trip_is_read_where_it_keeps_it() {
    let mut linux = [0xFFu8; TCP_INFO_THROUGH_RTT];
    linux[68..72].copy_from_slice(&1_234u32.to_ne_bytes());
    let mut macos = [0xFFu8; TCP_CONNECTION_INFO_THROUGH_SRTT];
    macos[44..48].copy_from_slice(&7u32.to_ne_bytes());
    assert_eq!(
      (linux_round_trip_in(&linux), macos_round_trip_in(&macos)),
      (
        Some(RoundTrip {
          ns: 1_234_000,
          resolution_ns: 1_000
        }),
        Some(RoundTrip {
          ns: 7_000_000,
          resolution_ns: 1_000_000
        })
      )
    );
  }
}

// ============================================================================== Unix (rustix)

#[cfg(unix)]
mod imp {
  use std::os::fd::{AsRawFd, OwnedFd};

  use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketAddr, SocketFlags, SocketType, bind as rx_bind,
    getsockname, recvfrom, sendto as rx_sendto, socket_with,
  };

  use super::{Io, Ipv4Addr, SocketAddrV4};
  use crate::driver::refused;
  use crate::error::RtError;

  /// A non-blocking OS socket owned here, a datagram or a stream one (closed on drop, by `OwnedFd`).
  #[derive(Debug)]
  pub(crate) struct Socket {
    fd: OwnedFd,
  }

  impl Socket {
    /// The readiness handle a `crate::readiness` future registers (the raw fd).
    pub(crate) fn raw_id(&self) -> i32 {
      self.fd.as_raw_fd()
    }
  }

  /// The socket's kernel receive buffer (`SO_RCVBUF`) in bytes.
  pub(crate) fn recv_buffer_bytes(socket: &Socket) -> Result<usize, RtError> {
    rustix::net::sockopt::socket_recv_buffer_size(&socket.fd).map_err(|e| refused("getsockopt", e))
  }

  pub(crate) fn dgram_socket() -> Result<Socket, RtError> {
    let fd = new_socket(SocketType::DGRAM, "socket(DGRAM)")?;
    set_dont_fragment(&fd)?;
    Ok(Socket { fd })
  }

  /// A non-blocking, close-on-exec INET socket of `kind`, made so in the one call on Linux (`SOCK_CLOEXEC |
  /// SOCK_NONBLOCK`, socket(2)): a process another thread starts between a `socket()` and a later `fcntl` would keep a
  /// copy for its whole life, its copy never marked. `call` names the creation in a refusal.
  #[cfg(target_os = "linux")]
  fn new_socket(kind: SocketType, call: &'static str) -> Result<OwnedFd, RtError> {
    socket_with(
      AddressFamily::INET,
      kind,
      SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
      None,
    )
    .map_err(|e| refused(call, e))
  }

  /// A non-blocking, close-on-exec INET socket of `kind`: macOS's `socket()` takes no such flags, so both are set right
  /// after it, and a process another thread starts in that window can keep a copy (Apple offers no atomic form).
  #[cfg(not(target_os = "linux"))]
  fn new_socket(kind: SocketType, call: &'static str) -> Result<OwnedFd, RtError> {
    let fd = socket_with(AddressFamily::INET, kind, SocketFlags::empty(), None)
      .map_err(|e| refused(call, e))?;
    set_nonblocking_cloexec(&fd)?;
    Ok(fd)
  }

  /// Sets the don't-fragment bit on every datagram the socket sends, and has the kernel leave the
  /// sizing to the transport (RFC 8899 §3: a packetization layer that probes the path needs its probes
  /// dropped, not fragmented, when too large; §4.4: a datagram larger than the local interface then
  /// fails its send with `EMSGSIZE`). Linux: `IP_PMTUDISC_PROBE` sets DF and ignores the kernel's own
  /// path-MTU cache, so the transport's probes decide.
  #[cfg(target_os = "linux")]
  fn set_dont_fragment(fd: &OwnedFd) -> Result<(), RtError> {
    rustix::net::sockopt::set_ip_mtu_discover(fd, rustix::net::sockopt::Ipv4PathMtuDiscovery::PROBE)
      .map_err(|e| refused("setsockopt(IP_MTU_DISCOVER)", e))
  }

  /// macOS: `IP_DONTFRAG` sets DF on each datagram (see the Linux arm).
  #[cfg(target_os = "macos")]
  fn set_dont_fragment(fd: &OwnedFd) -> Result<(), RtError> {
    let on: libc::c_int = 1;
    let len = libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(libc::socklen_t::MAX);
    // SAFETY: `IP_DONTFRAG` takes an `int`; the pointer and length name one live local `c_int`, and the
    // descriptor is this socket's, open for the call.
    let outcome = unsafe {
      libc::setsockopt(
        fd.as_raw_fd(),
        libc::IPPROTO_IP,
        libc::IP_DONTFRAG,
        (&raw const on).cast::<libc::c_void>(),
        len,
      )
    };
    if outcome == 0 {
      Ok(())
    } else {
      Err(RtError::os("setsockopt(IP_DONTFRAG)"))
    }
  }

  pub(crate) fn bind(socket: &Socket, addr: SocketAddrV4) -> Result<(), RtError> {
    rx_bind(&socket.fd, &addr).map_err(|e| refused("bind", e))
  }

  /// An already-bound OS socket the caller hands over (the socket-activation shape): the port was never
  /// released between the caller's bind and this adoption, so nothing can take it in between. Refused
  /// unless it is a datagram socket; made close-on-exec and non-blocking like one this seam created.
  pub(crate) fn adopt(fd: OwnedDatagram) -> Result<Socket, RtError> {
    let kind =
      rustix::net::sockopt::socket_type(&fd).map_err(|e| refused("getsockopt(SO_TYPE)", e))?;
    if kind != SocketType::DGRAM {
      return Err(refused("adopt(SO_TYPE)", rustix::io::Errno::PROTOTYPE));
    }
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)
      .map_err(|e| refused("fcntl(CLOEXEC)", e))?;
    rustix::io::ioctl_fionbio(&fd, true).map_err(|e| refused("ioctl(FIONBIO)", e))?;
    set_dont_fragment(&fd)?;
    Ok(Socket { fd })
  }

  /// The owned OS handle [`adopt`] takes: a file descriptor.
  pub(crate) type OwnedDatagram = OwnedFd;

  /// Gives up the socket's descriptor — the counterpart to [`adopt`], for a supervisor that binds a
  /// socket and hands it to the process it spawns.
  pub(crate) fn into_owned(socket: Socket) -> OwnedDatagram {
    socket.fd
  }

  pub(crate) fn local_addr(socket: &Socket) -> Result<SocketAddrV4, RtError> {
    match SocketAddr::try_from(getsockname(&socket.fd).map_err(|e| refused("getsockname", e))?) {
      Ok(SocketAddr::V4(v4)) => Ok(v4),
      _ => Err(refused("getsockname", rustix::io::Errno::AFNOSUPPORT)),
    }
  }

  pub(crate) fn recv_from(
    socket: &Socket,
    buf: &mut [u8],
  ) -> Result<Io<(usize, SocketAddrV4)>, RtError> {
    match recvfrom(&socket.fd, buf, RecvFlags::empty()) {
      Ok((n, _flags, Some(from))) => match SocketAddr::try_from(from) {
        Ok(SocketAddr::V4(v4)) => Ok(Io::Ready((n, v4))),
        _ => Err(refused("recvfrom", rustix::io::Errno::AFNOSUPPORT)),
      },
      Ok((n, _flags, None)) => Ok(Io::Ready((n, SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)))),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("recvfrom", e)),
    }
  }

  pub(crate) fn send_to(
    socket: &Socket,
    buf: &[u8],
    addr: SocketAddrV4,
  ) -> Result<Io<usize>, RtError> {
    match rx_sendto(&socket.fd, buf, SendFlags::empty(), &addr) {
      Ok(n) => Ok(Io::Ready(n)),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("sendto", e)),
    }
  }

  // ---------------------------------------------------------------------------- streams (TCP)

  /// The owned OS handle a stream or a listener is handed over as: a file descriptor.
  pub(crate) type OwnedStream = OwnedFd;

  /// The flags of a [`discard`]: Linux drops the bytes in the kernel; elsewhere they are copied out.
  #[cfg(target_os = "linux")]
  const DISCARD_FLAGS: RecvFlags = RecvFlags::TRUNC;
  /// See the Linux arm.
  #[cfg(not(target_os = "linux"))]
  const DISCARD_FLAGS: RecvFlags = RecvFlags::empty();

  /// Format: the option naming the kernel's connection record and the established state's number in it: Linux
  /// `TCP_INFO` with `TCP_ESTABLISHED` (`include/net/tcp_states.h`, 1).
  #[cfg(target_os = "linux")]
  const TCP_STATE_OPTION: libc::c_int = libc::TCP_INFO;
  /// Format: Linux `TCP_ESTABLISHED` (`include/net/tcp_states.h`), the state byte of an established connection.
  #[cfg(target_os = "linux")]
  const TCP_ESTABLISHED: u8 = 1;
  /// Format: macOS `TCP_CONNECTION_INFO` with `TCPS_ESTABLISHED` (`<netinet/tcp_fsm.h>`, 4).
  #[cfg(not(target_os = "linux"))]
  const TCP_STATE_OPTION: libc::c_int = libc::TCP_CONNECTION_INFO;
  /// Format: macOS `TCPS_ESTABLISHED` (`<netinet/tcp_fsm.h>`), the state byte of an established connection.
  #[cfg(not(target_os = "linux"))]
  const TCP_ESTABLISHED: u8 = 4;

  /// Marks `fd` close-on-exec and non-blocking (applied to a fresh socket and to each accepted one, which does not
  /// inherit non-blocking on macOS/BSD).
  fn set_nonblocking_cloexec(fd: &OwnedFd) -> Result<(), RtError> {
    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)
      .map_err(|e| refused("fcntl(CLOEXEC)", e))?;
    rustix::io::ioctl_fionbio(fd, true).map_err(|e| refused("ioctl(FIONBIO)", e))?;
    Ok(())
  }

  /// A connected stream made ready to serve: non-blocking, close-on-exec and `TCP_NODELAY` ([`set_nodelay`]).
  fn prepared(fd: OwnedFd) -> Result<Socket, RtError> {
    set_nonblocking_cloexec(&fd)?;
    let socket = Socket { fd };
    set_nodelay(&socket)?;
    Ok(socket)
  }

  /// Creates a non-blocking, close-on-exec INET stream socket ([`new_socket`]): the driver provides the waiting, and
  /// the descriptor is not inherited across an exec.
  pub(crate) fn stream_socket() -> Result<Socket, RtError> {
    Ok(Socket {
      fd: new_socket(SocketType::STREAM, "socket(STREAM)")?,
    })
  }

  /// Enables `SO_REUSEPORT` on Linux so every shard of a multi-shard server can bind its own listening socket on
  /// the same port with an independent kernel accept queue and zero cross-shard accept contention (Linux 3.9+
  /// `socket(7)`). Off Linux, TCP `SO_REUSEPORT` does not load-balance across sockets, so those platforms share
  /// one listening socket via [`clone_listener`] instead.
  #[cfg(target_os = "linux")]
  pub(crate) fn set_reuseport(socket: &Socket) -> Result<(), RtError> {
    rustix::net::sockopt::set_socket_reuseport(&socket.fd, true)
      .map_err(|e| refused("setsockopt(SO_REUSEPORT)", e))
  }

  /// No-op off Linux (see the Linux arm).
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn set_reuseport(_socket: &Socket) -> Result<(), RtError> {
    Ok(())
  }

  pub(crate) fn listen(socket: &Socket, backlog: i32) -> Result<(), RtError> {
    rustix::net::listen(&socket.fd, backlog).map_err(|e| refused("listen", e))
  }

  /// Whether an `accept`/`accept4` error means only that the queued peer reset or aborted before
  /// the socket was dequeued (Linux `accept(2)` and BSD transient peer errors): the listener is
  /// healthy and must keep accepting subsequent connections.
  fn accept_peer_aborted(err: rustix::io::Errno) -> bool {
    matches!(
      err,
      rustix::io::Errno::CONNABORTED
        | rustix::io::Errno::CONNRESET
        | rustix::io::Errno::PROTO
        | rustix::io::Errno::NETDOWN
        | rustix::io::Errno::HOSTUNREACH
        | rustix::io::Errno::NOPROTOOPT
        | rustix::io::Errno::HOSTDOWN
        | rustix::io::Errno::NETUNREACH
        | rustix::io::Errno::OPNOTSUPP
        | rustix::io::Errno::NETRESET
    )
  }

  /// Whether configuring an already-accepted client descriptor (`setsockopt(TCP_NODELAY)`) failed
  /// solely because the peer reset or closed its half before configuration ran (macOS/BSD returns
  /// `EINVAL`; Linux/BSD can return `ECONNRESET`/`ENOTCONN`/`EPIPE`/`ECONNABORTED`): drop that one
  /// dead client socket without failing the listener.
  fn accepted_peer_gone(err: rustix::io::Errno) -> bool {
    matches!(
      err,
      rustix::io::Errno::INVAL
        | rustix::io::Errno::CONNRESET
        | rustix::io::Errno::NOTCONN
        | rustix::io::Errno::PIPE
        | rustix::io::Errno::CONNABORTED
    )
  }

  /// The next pending connection on `listener`, made ready to serve: on Linux close-on-exec and non-blocking as it is
  /// accepted (`accept4`, the reason [`new_socket`] gives), then `TCP_NODELAY`. A peer that aborted in the backlog is
  /// dropped and reported as [`Io::Interrupted`] so the listener keeps serving healthy peers.
  #[cfg(target_os = "linux")]
  pub(crate) fn accept(listener: &Socket) -> Result<Io<Socket>, RtError> {
    match rustix::net::accept_with(&listener.fd, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK) {
      Ok(fd) => {
        let socket = Socket { fd };
        match rustix::net::sockopt::set_tcp_nodelay(&socket.fd, true) {
          Ok(()) => Ok(Io::Ready(socket)),
          Err(e) if accepted_peer_gone(e) => Ok(Io::Interrupted),
          Err(e) => Err(refused("setsockopt(TCP_NODELAY)", e)),
        }
      }
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) if accept_peer_aborted(e) => Ok(Io::Interrupted),
      Err(e) => Err(refused("accept4", e)),
    }
  }

  /// The next pending connection on `listener`, made ready to serve ([`prepared`]): macOS has no `accept4`, so the
  /// flags are set right after the accept. A peer that aborted in the backlog is dropped and reported as
  /// [`Io::Interrupted`] so the listener keeps serving healthy peers.
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn accept(listener: &Socket) -> Result<Io<Socket>, RtError> {
    match rustix::net::accept(&listener.fd) {
      Ok(fd) => {
        set_nonblocking_cloexec(&fd)?;
        let socket = Socket { fd };
        match rustix::net::sockopt::set_tcp_nodelay(&socket.fd, true) {
          Ok(()) => Ok(Io::Ready(socket)),
          Err(e) if accepted_peer_gone(e) => Ok(Io::Interrupted),
          Err(e) => Err(refused("setsockopt(TCP_NODELAY)", e)),
        }
      }
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) if accept_peer_aborted(e) => Ok(Io::Interrupted),
      Err(e) => Err(refused("accept", e)),
    }
  }

  /// Begins `socket`'s connection to `addr`: `Ready` when it connected at once, `WouldBlock` while the handshake
  /// runs (`EINPROGRESS`), when the caller awaits writability and then asks [`connected`].
  pub(crate) fn connect(socket: &Socket, addr: SocketAddrV4) -> Result<Io<()>, RtError> {
    match rustix::net::connect(&socket.fd, &addr) {
      Ok(()) => Ok(Io::Ready(())),
      Err(rustix::io::Errno::INPROGRESS) => Ok(Io::WouldBlock),
      Err(e) => Err(refused("connect", e)),
    }
  }

  /// How a handshake that ran ended: the socket's pending error (`SO_ERROR`), a refused connection among them.
  pub(crate) fn connected(socket: &Socket) -> Result<(), RtError> {
    match rustix::net::sockopt::socket_error(&socket.fd)
      .map_err(|e| refused("getsockopt(SO_ERROR)", e))?
    {
      Ok(()) => Ok(()),
      Err(err) => Err(refused("connect", err)),
    }
  }

  /// `TCP_NODELAY`, so a small write leaves at once instead of waiting for the peer to acknowledge the previous one
  /// (Nagle, RFC 896; `crate::tcp` says why every stream here wants it).
  pub(crate) fn set_nodelay(socket: &Socket) -> Result<(), RtError> {
    rustix::net::sockopt::set_tcp_nodelay(&socket.fd, true)
      .map_err(|e| refused("setsockopt(TCP_NODELAY)", e))
  }

  pub(crate) fn read(socket: &Socket, buf: &mut [u8]) -> Result<Io<usize>, RtError> {
    match rustix::io::read(&socket.fd, buf) {
      Ok(n) => Ok(Io::Ready(n)),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("read", e)),
    }
  }

  pub(crate) fn write(socket: &Socket, buf: &[u8]) -> Result<Io<usize>, RtError> {
    match rustix::io::write(&socket.fd, buf) {
      Ok(n) => Ok(Io::Ready(n)),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::NOBUFS) => Ok(Io::NoBufs),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("write", e)),
    }
  }

  pub(crate) fn write_vectored(
    socket: &Socket,
    slices: &[std::io::IoSlice<'_>],
  ) -> Result<Io<usize>, RtError> {
    match rustix::io::writev(&socket.fd, slices) {
      Ok(n) => Ok(Io::Ready(n)),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::NOBUFS) => Ok(Io::NoBufs),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("writev", e)),
    }
  }

  /// The bytes at the head of the receive queue copied into `buf`, left queued (`MSG_PEEK`).
  pub(crate) fn peek(socket: &Socket, buf: &mut [u8]) -> Result<Io<usize>, RtError> {
    match rustix::net::recv(&socket.fd, buf, RecvFlags::PEEK) {
      Ok((n, _)) => Ok(Io::Ready(n)),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("recv(MSG_PEEK)", e)),
    }
  }

  /// Up to `into.len()` bytes consumed from the head of the receive queue and dropped: in the kernel on Linux
  /// (`MSG_TRUNC` on a TCP socket, tcp(7)), copied into `into` elsewhere.
  pub(crate) fn discard(socket: &Socket, into: &mut [u8]) -> Result<Io<usize>, RtError> {
    match rustix::net::recv(&socket.fd, into, DISCARD_FLAGS) {
      Ok((n, _)) => Ok(Io::Ready(n)),
      Err(rustix::io::Errno::AGAIN) => Ok(Io::WouldBlock),
      Err(rustix::io::Errno::INTR) => Ok(Io::Interrupted),
      Err(e) => Err(refused("recv(discard)", e)),
    }
  }

  /// Sets an integer socket option `rustix` does not wrap (`SO_RCVLOWAT`, `SO_SNDLOWAT`).
  fn set_int_option(
    fd: &OwnedFd,
    level: libc::c_int,
    name: libc::c_int,
    value: i32,
  ) -> Result<(), rustix::io::Errno> {
    let length = libc::socklen_t::try_from(size_of::<i32>()).unwrap_or(0);
    // SAFETY: `fd` is a live socket this stream owns for the call; the value pointer names an `i32` on this frame
    // that outlives the call, and the length passed is that `i32`'s size, so the kernel reads exactly the bytes it is
    // given.
    let result = unsafe {
      libc::setsockopt(
        fd.as_raw_fd(),
        level,
        name,
        std::ptr::from_ref(&value).cast::<libc::c_void>(),
        length,
      )
    };
    if result == 0 {
      Ok(())
    } else {
      Err(
        rustix::io::Errno::from_io_error(&std::io::Error::last_os_error())
          .unwrap_or(rustix::io::Errno::INVAL),
      )
    }
  }

  /// Reads a socket option `rustix` does not wrap into `into` (the kernel copies at most its length; an option whose
  /// value it shortens below that length is refused, since the caller reads every byte it asked for).
  fn get_option(
    fd: &OwnedFd,
    level: libc::c_int,
    name: libc::c_int,
    into: &mut [u8],
  ) -> Result<(), rustix::io::Errno> {
    let asked = libc::socklen_t::try_from(into.len()).map_err(|_| rustix::io::Errno::INVAL)?;
    let mut length = asked;
    // SAFETY: `fd` is a live socket this stream owns for the call; `into` is a buffer the caller owns for the call,
    // and `length` (on this frame, which the kernel may lower) says its size, so the kernel writes at most those bytes.
    let result = unsafe {
      libc::getsockopt(
        fd.as_raw_fd(),
        level,
        name,
        into.as_mut_ptr().cast::<libc::c_void>(),
        &raw mut length,
      )
    };
    if result != 0 {
      return Err(
        rustix::io::Errno::from_io_error(&std::io::Error::last_os_error())
          .unwrap_or(rustix::io::Errno::INVAL),
      );
    }
    if length < asked {
      return Err(rustix::io::Errno::INVAL);
    }
    Ok(())
  }

  /// Probes this host's maximum accepted `SO_SNDBUF` size on an ephemeral stream socket (zero
  /// `unsafe`, zero magic ceilings), bounded above by `upper_bound` and cached lock-free without
  /// latching transient errors or poisoning later larger bounds.
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn probed_max_sockbuf_bytes(upper_bound: usize) -> usize {
    use rustix::net::sockopt;
    static CEILING: super::SockbufCeilingCache = super::SockbufCeilingCache::new();
    super::cached_sockbuf_ceiling(&CEILING, upper_bound, |bound| {
      let Ok(socket) = stream_socket() else {
        return 0;
      };
      let fd = &socket.fd;
      let Ok(send0) = sockopt::socket_send_buffer_size(fd) else {
        return 0;
      };
      super::probe_sockbuf_ceiling(send0, bound, |candidate| {
        sockopt::set_socket_send_buffer_size(fd, candidate).ok()?;
        sockopt::socket_send_buffer_size(fd).ok()
      })
    })
  }

  /// Linux TCP send buffers autotune natively up to `tcp_wmem[2]`, so no manual `SO_SNDBUF`
  /// ceiling probe is needed.
  #[cfg(target_os = "linux")]
  pub(crate) fn probed_max_sockbuf_bytes(upper_bound: usize) -> usize {
    upper_bound
  }

  /// The BSD arm of [`reserve_send_buffer`]: sets only `SO_SNDBUF` and verifies the kernel kept at
  /// least `buffer_bytes`, skipping receive-buffer allocation for send-only streaming.
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn reserve_send_buffer(socket: &Socket, buffer_bytes: usize) -> Result<(), RtError> {
    use rustix::net::sockopt;
    let fd = &socket.fd;
    sockopt::set_socket_send_buffer_size(fd, buffer_bytes)
      .map_err(|e| refused("setsockopt(SO_SNDBUF)", e))?;
    let send =
      sockopt::socket_send_buffer_size(fd).map_err(|e| refused("getsockopt(SO_SNDBUF)", e))?;
    if send < buffer_bytes {
      return Err(refused("setsockopt(SO_SNDBUF)", rustix::io::Errno::NOBUFS));
    }
    Ok(())
  }

  /// The Linux arm of [`reserve_send_buffer`]: TCP send buffers autotune natively without locking
  /// `SO_SNDBUF` at `wmem_max` or touching `SO_RCVLOWAT`.
  #[cfg(target_os = "linux")]
  pub(crate) fn reserve_send_buffer(_socket: &Socket, _buffer_bytes: usize) -> Result<(), RtError> {
    Ok(())
  }

  /// The BSD arm of [`reserve_buffers`]: asks the kernel directly for both buffers and reads both
  /// back, refusing `NOBUFS` only when the OS itself kept less than requested.
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn reserve_buffers(socket: &Socket, buffer_bytes: usize) -> Result<(), RtError> {
    use rustix::net::sockopt;
    let fd = &socket.fd;
    sockopt::set_socket_send_buffer_size(fd, buffer_bytes)
      .map_err(|e| refused("setsockopt(SO_SNDBUF)", e))?;
    sockopt::set_socket_recv_buffer_size(fd, buffer_bytes)
      .map_err(|e| refused("setsockopt(SO_RCVBUF)", e))?;
    let send =
      sockopt::socket_send_buffer_size(fd).map_err(|e| refused("getsockopt(SO_SNDBUF)", e))?;
    let receive =
      sockopt::socket_recv_buffer_size(fd).map_err(|e| refused("getsockopt(SO_RCVBUF)", e))?;
    if send < buffer_bytes || receive < buffer_bytes {
      return Err(refused(
        "setsockopt(SO_SNDBUF/SO_RCVBUF)",
        rustix::io::Errno::NOBUFS,
      ));
    }
    Ok(())
  }

  /// The Linux arm of [`reserve_buffers`]: the receive buffer grown once, at admission, by raising the low-water mark
  /// to `buffer_bytes` and setting it back (`tcp_set_rcvlowat` raises an unlocked socket's buffer to fit the mark, up
  /// to `tcp_rmem[2]`, with no privilege; `SO_RCVBUF` is capped by `rmem_max` and would lock autotuning). Without it a
  /// reader that peeks and never consumes (A-113) can deadlock: autotuning grows the buffer from what the application
  /// consumes, so it stays at `tcp_rmem`'s default, and the kernel's per-segment overhead filled that with one third of
  /// a record (44,416 bytes of payload charged as 129,984 against a 131,072-byte buffer, Linux 6.12). The window
  /// closes, the record never completes, and the NFS client waited about 10 s and dialed again
  /// (`docs/bugs/2026-10-08-the-first-large-nfs-write-on-linux-stalls-ten-seconds.md`). The send buffer autotunes.
  #[cfg(target_os = "linux")]
  pub(crate) fn reserve_buffers(socket: &Socket, buffer_bytes: usize) -> Result<(), RtError> {
    let value = i32::try_from(buffer_bytes).unwrap_or(i32::MAX);
    set_int_option(&socket.fd, libc::SOL_SOCKET, libc::SO_RCVLOWAT, value)
      .map_err(|e| refused("setsockopt(SO_RCVLOWAT)", e))?;
    set_int_option(&socket.fd, libc::SOL_SOCKET, libc::SO_RCVLOWAT, 1)
      .map_err(|e| refused("setsockopt(SO_RCVLOWAT)", e))
  }

  /// The BSD arm of [`make_sends_whole`]: the send buffer must hold the record, then the low-water mark is it.
  /// Whether every send of at most `record_bytes` is now whole.
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn make_sends_whole(socket: &Socket, record_bytes: usize) -> Result<bool, RtError> {
    let buffer = rustix::net::sockopt::socket_send_buffer_size(&socket.fd)
      .map_err(|e| refused("getsockopt(SO_SNDBUF)", e))?;
    if buffer < record_bytes {
      return Err(refused(
        "setsockopt(SO_SNDLOWAT)",
        rustix::io::Errno::NOBUFS,
      ));
    }
    let value = i32::try_from(record_bytes)
      .map_err(|_| refused("setsockopt(SO_SNDLOWAT)", rustix::io::Errno::RANGE))?;
    set_int_option(&socket.fd, libc::SOL_SOCKET, libc::SO_SNDLOWAT, value)
      .map_err(|e| refused("setsockopt(SO_SNDLOWAT)", e))?;
    Ok(true)
  }

  /// The Linux arm of [`make_sends_whole`]: `SO_SNDLOWAT` is fixed (socket(7)), and a send copies what fits.
  #[cfg(target_os = "linux")]
  pub(crate) fn make_sends_whole(_socket: &Socket, _record_bytes: usize) -> Result<bool, RtError> {
    Ok(false)
  }

  /// Sets the receive low-water mark (`SO_RCVLOWAT`) to `bytes` and reads it back, refused where the kernel kept less.
  pub(crate) fn want_bytes(socket: &Socket, bytes: usize) -> Result<(), RtError> {
    let value = i32::try_from(bytes.max(1)).unwrap_or(i32::MAX);
    set_int_option(&socket.fd, libc::SOL_SOCKET, libc::SO_RCVLOWAT, value)
      .map_err(|e| refused("setsockopt(SO_RCVLOWAT)", e))?;
    let mut kept = [0u8; size_of::<i32>()];
    get_option(&socket.fd, libc::SOL_SOCKET, libc::SO_RCVLOWAT, &mut kept)
      .map_err(|e| refused("getsockopt(SO_RCVLOWAT)", e))?;
    if i32::from_ne_bytes(kept) < value {
      return Err(refused(
        "setsockopt(SO_RCVLOWAT)",
        rustix::io::Errno::NOBUFS,
      ));
    }
    Ok(())
  }

  /// Whether the connection is still established, from the kernel's own connection record (Linux `TCP_INFO`, macOS
  /// `TCP_CONNECTION_INFO`): both copy out as much of it as the caller's length asks, and its first byte is the state.
  pub(crate) fn established(socket: &Socket) -> Result<bool, RtError> {
    let mut state = [0u8; 1];
    get_option(&socket.fd, libc::IPPROTO_TCP, TCP_STATE_OPTION, &mut state)
      .map_err(|e| refused("getsockopt(TCP state)", e))?;
    Ok(state == [TCP_ESTABLISHED])
  }

  /// The connection's round trip as its kernel measured it (`crate::tcp::RoundTrip`), from the record
  /// [`established`] reads: Linux `TCP_INFO`'s `tcpi_rtt`.
  #[cfg(target_os = "linux")]
  pub(crate) fn round_trip(socket: &Socket) -> Result<crate::tcp::RoundTrip, RtError> {
    let mut info = [0u8; super::TCP_INFO_THROUGH_RTT];
    get_option(&socket.fd, libc::IPPROTO_TCP, libc::TCP_INFO, &mut info)
      .map_err(|e| refused("getsockopt(TCP_INFO)", e))?;
    super::linux_round_trip_in(&info).ok_or_else(|| invalid("getsockopt(TCP_INFO)"))
  }

  /// See the Linux arm: macOS `TCP_CONNECTION_INFO`'s `tcpi_srtt`.
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn round_trip(socket: &Socket) -> Result<crate::tcp::RoundTrip, RtError> {
    let mut info = [0u8; super::TCP_CONNECTION_INFO_THROUGH_SRTT];
    get_option(
      &socket.fd,
      libc::IPPROTO_TCP,
      libc::TCP_CONNECTION_INFO,
      &mut info,
    )
    .map_err(|e| refused("getsockopt(TCP_CONNECTION_INFO)", e))?;
    super::macos_round_trip_in(&info).ok_or_else(|| invalid("getsockopt(TCP_CONNECTION_INFO)"))
  }

  /// The bytes this stream's writers have handed the kernel since the connection was made (A-550): `tcpi_bytes_acked`
  /// plus `SIOCOUTQ`, settled against acknowledgements arriving between the two readings ([`super::settle_handed`]).
  ///
  /// The first is `snd_una`'s progress from its start (`tcp_snd_una_update` adds `ack - snd_una` and nothing else
  /// does, net/ipv4/tcp_input.c; `tcp_disconnect` zeroes it, net/ipv4/tcp.c) and the second `write_seq - snd_una`
  /// (`tcp_ioctl`, net/ipv4/tcp.c; `SIOCOUTQ` is `TIOCOUTQ`, include/uapi/linux/sockios.h), so their sum is `write_seq`'s
  /// progress: every byte written, and one more once a FIN is queued (`tcp_send_fin`, net/ipv4/tcp_output.c). An
  /// accepted connection counts no SYN: its socket starts with `snd_una` and `write_seq` both one past the SYN-ACK's
  /// sequence number (`tcp_create_openreq_child`, net/ipv4/tcp_minisocks.c), its count is its listener's, copied
  /// (`sk_clone`, net/core/sock.c) from a zeroed allocation (`sk_alloc`) that sends nothing, and the handshake's last ACK
  /// moves `snd_una` by nothing (the `TCP_SYN_RECV` step writes it directly). Read 2026-11-19 at v6.12 and mainline.
  /// `None` where the kernel's record ends before the count (before Linux 4.1).
  #[cfg(target_os = "linux")]
  pub(crate) fn bytes_handed(socket: &Socket) -> Result<Option<u64>, RtError> {
    super::settle_handed(|| bytes_acked(socket), || send_queue(socket))
  }

  /// `tcpi_bytes_acked` of the stream's connection, or none where the kernel's record ends before it: `get_option`
  /// refuses a copy shorter than it asked, which is how such a kernel answers.
  #[cfg(target_os = "linux")]
  fn bytes_acked(socket: &Socket) -> Result<Option<u64>, RtError> {
    let mut info = [0u8; super::TCP_INFO_THROUGH_BYTES_ACKED];
    match get_option(&socket.fd, libc::IPPROTO_TCP, libc::TCP_INFO, &mut info) {
      Ok(()) => Ok(super::bytes_acked_in(&info)),
      Err(rustix::io::Errno::INVAL) => Ok(None),
      Err(e) => Err(refused("getsockopt(TCP_INFO)", e)),
    }
  }

  /// The bytes queued on the stream's connection and not yet acknowledged, sent or not (`SIOCOUTQ`).
  #[cfg(target_os = "linux")]
  fn send_queue(socket: &Socket) -> Result<u64, RtError> {
    let mut queued: libc::c_int = 0;
    // SAFETY: `socket.fd` is a live socket this stream owns for the call; `SIOCOUTQ` (`TIOCOUTQ`) writes one `int`
    // through its argument (`tcp_ioctl`, net/ipv4/tcp.c), which points at `queued`, live on this frame for the call.
    let result = unsafe { libc::ioctl(socket.fd.as_raw_fd(), libc::TIOCOUTQ, &raw mut queued) };
    if result != 0 {
      return Err(refused(
        "ioctl(SIOCOUTQ)",
        rustix::io::Errno::from_io_error(&std::io::Error::last_os_error())
          .unwrap_or(rustix::io::Errno::INVAL),
      ));
    }
    u64::try_from(queued).map_err(|_| refused("ioctl(SIOCOUTQ)", rustix::io::Errno::RANGE))
  }

  /// No count on macOS and the BSDs: their sends of a record are made whole instead ([`make_sends_whole`]), so a held
  /// connection needs none (A-113).
  #[cfg(not(target_os = "linux"))]
  pub(crate) fn bytes_handed(_socket: &Socket) -> Result<Option<u64>, RtError> {
    Ok(None)
  }

  /// Ends both directions of the connection, whoever else holds a copy of its descriptor.
  pub(crate) fn shutdown(socket: &Socket) -> Result<(), RtError> {
    rustix::net::shutdown(&socket.fd, rustix::net::Shutdown::Both)
      .map_err(|e| refused("shutdown", e))
  }

  /// Ends this side's sending (`SHUT_WR`) and keeps its receiving: the peer reads end of stream after every byte sent.
  pub(crate) fn shutdown_write(socket: &Socket) -> Result<(), RtError> {
    rustix::net::shutdown(&socket.fd, rustix::net::Shutdown::Write)
      .map_err(|e| refused("shutdown(SHUT_WR)", e))
  }

  /// A listening socket handed over (a supervisor's, across an exec), made non-blocking and close-on-exec.
  pub(crate) fn adopt_listener(fd: OwnedStream) -> Result<Socket, RtError> {
    set_nonblocking_cloexec(&fd)?;
    Ok(Socket { fd })
  }

  /// Duplicates a listening socket into a fresh close-on-exec descriptor sharing the same underlying open file
  /// description (already non-blocking), so every shard of a multi-shard server can accept in parallel off one
  /// bound or anchor-held listener.
  pub(crate) fn clone_listener(socket: &Socket) -> Result<Socket, RtError> {
    let fd = rustix::io::fcntl_dupfd_cloexec(&socket.fd, 0)
      .map_err(|e| refused("fcntl(F_DUPFD_CLOEXEC)", e))?;
    Ok(Socket { fd })
  }

  /// A connected stream handed over (from another shard, or across an exec), made ready to serve ([`prepared`]).
  pub(crate) fn adopt_stream(fd: OwnedStream) -> Result<Socket, RtError> {
    prepared(fd)
  }

  /// The socket's descriptor, borrowed: to hand a duplicate to another process by `SCM_RIGHTS`.
  pub(crate) fn as_fd(socket: &Socket) -> std::os::fd::BorrowedFd<'_> {
    std::os::fd::AsFd::as_fd(&socket.fd)
  }

  /// A send the kernel took nothing of without blocking: the stream is broken (`EPIPE`).
  pub(crate) fn broken_pipe(call: &'static str) -> RtError {
    refused(call, rustix::io::Errno::PIPE)
  }

  /// A request the caller's own arguments made impossible (`EINVAL`).
  pub(crate) fn invalid(call: &'static str) -> RtError {
    refused(call, rustix::io::Errno::INVAL)
  }

  /// A call that would have had to wait where the caller knew it would not (`EAGAIN`).
  pub(crate) fn would_block(call: &'static str) -> RtError {
    refused(call, rustix::io::Errno::AGAIN)
  }

  #[cfg(test)]
  #[cfg(target_os = "linux")]
  mod tests {
    use std::os::fd::OwnedFd;

    use super::{Socket, bytes_handed, local_addr};

    /// A blocking loopback connection: the accepted end and the dialling end.
    fn pair() -> (OwnedFd, OwnedFd) {
      use rustix::net::{AddressFamily, SocketType};
      let listener = Socket {
        fd: rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None).unwrap(),
      };
      let loopback = core::net::SocketAddrV4::new(core::net::Ipv4Addr::LOCALHOST, 0);
      rustix::net::bind(&listener.fd, &loopback).unwrap();
      rustix::net::listen(&listener.fd, 1).unwrap();
      let address = local_addr(&listener).unwrap();
      let dialler = rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
      rustix::net::connect(&dialler, &address).unwrap();
      let accepted = rustix::net::accept(&listener.fd).unwrap();
      (accepted, dialler)
    }

    /// §4.6, A-113's Linux half, A-550: an accepted connection's count is every byte its writer handed the kernel and
    /// no SYN. Do: accept a loopback connection and read its count; write 1,000 bytes its peer has not read and read
    /// it; let the peer read them all and read it again. Expect 0, then 1,000, then 1,000: the bytes move from the
    /// queue to the acknowledged count, and their sum stays.
    #[test]
    #[cfg_attr(miri, ignore = "Miri's isolation has no sockets; plain lanes run it")]
    fn an_accepted_connection_counts_every_byte_written_and_no_syn() {
      let (accepted, dialler) = pair();
      let socket = Socket { fd: accepted };
      assert_eq!(bytes_handed(&socket), Ok(Some(0)), "fresh: no SYN counted");
      let written = rustix::io::write(&socket.fd, &[7u8; 1_000]).unwrap();
      assert_eq!(written, 1_000);
      assert_eq!(
        bytes_handed(&socket),
        Ok(Some(1_000)),
        "queued or acknowledged"
      );
      let mut read = 0;
      let mut buffer = [0u8; 1_000];
      while read < 1_000 {
        read += rustix::io::read(&dialler, &mut buffer[read..]).unwrap();
      }
      assert_eq!(bytes_handed(&socket), Ok(Some(1_000)), "read by the peer");
    }
  }
}

// ============================================================================== Windows (Winsock 2)

#[cfg(windows)]
mod imp {
  use std::os::windows::io::{FromRawSocket, IntoRawSocket};
  use std::sync::OnceLock;

  use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
  use windows_sys::Win32::Networking::WinSock::{
    AF_INET, FIONBIO, IN_ADDR, IN_ADDR_0, INVALID_SOCKET, IP_DONTFRAGMENT, IPPROTO_IP, IPPROTO_TCP,
    IPPROTO_UDP, MSG_PEEK, SD_BOTH, SD_SEND, SIO_TCP_INFO, SIO_UDP_CONNRESET, SIO_UDP_NETRESET,
    SO_ERROR, SO_EXCLUSIVEADDRUSE, SO_RCVBUF, SO_RCVLOWAT, SO_SNDBUF, SO_TYPE, SOCK_DGRAM,
    SOCK_STREAM, SOCKADDR, SOCKADDR_IN, SOCKET, SOCKET_ERROR, SOL_SOCKET, TCP_INFO_v0, TCP_NODELAY,
    TCPSTATE_ESTABLISHED, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSABUF, WSADATA,
    WSAECONNABORTED, WSAECONNRESET, WSAEINTR, WSAEINVAL, WSAENETRESET, WSAENOBUFS, WSAENOTCONN,
    WSAESHUTDOWN, WSAEWOULDBLOCK, WSAGetLastError, WSAIoctl, WSASend, WSASocketW, WSAStartup,
    accept as ws_accept, bind as ws_bind, closesocket, connect as ws_connect, getsockname,
    getsockopt, ioctlsocket, listen as ws_listen, recv as ws_recv, recvfrom as ws_recvfrom,
    send as ws_send, sendto as ws_sendto, setsockopt, shutdown as ws_shutdown,
  };

  use super::{Io, Ipv4Addr, SocketAddrV4};
  use crate::error::RtError;

  /// A non-blocking Winsock socket owned here, a datagram or a stream one (closed on drop). Held as the raw
  /// `SOCKET`; the drop closes it once. Not `Copy`, so ownership is single.
  #[derive(Debug)]
  pub(crate) struct Socket {
    socket: SOCKET,
  }

  impl Drop for Socket {
    fn drop(&mut self) {
      // SAFETY: our socket, made by `WSASocketW`, accepted or adopted; closed exactly once here.
      unsafe { closesocket(self.socket) };
    }
  }

  /// Winsock must be initialized once per process before any socket call; `WSAStartup(2.2)` and no
  /// matching cleanup (process-lifetime) means one success suffices. A `OnceLock` makes it
  /// exactly-once with no lock on the data path.
  fn ensure_started() -> Result<(), RtError> {
    /// Format: the Winsock version to request in `WSAStartup` — 2.2, low byte major, high byte minor
    /// (`MAKEWORD(2, 2)` = `0x0202`), the version every current Windows provides.
    const WINSOCK_VERSION_2_2: u16 = 0x0202;
    static STARTED: OnceLock<bool> = OnceLock::new();
    let ok = *STARTED.get_or_init(|| {
      // SAFETY: an all-zero WSADATA is a valid, uninitialized out-param.
      let mut data: WSADATA = unsafe { std::mem::zeroed() };
      // SAFETY: `data` is a live, writable WSADATA; `WSAStartup` fills it and returns 0 on success.
      unsafe { WSAStartup(WINSOCK_VERSION_2_2, &mut data) == 0 }
    });
    if ok {
      Ok(())
    } else {
      Err(RtError::os("WSAStartup"))
    }
  }

  /// The last Winsock error as an `RtError`, carrying the `WSAGetLastError` code (the shape
  /// `RtError::os` gives on Unix).
  fn last(call: &'static str) -> RtError {
    RtError::DriverRefused {
      call,
      // SAFETY: a pure query of thread-local last-error state.
      code: Some(unsafe { WSAGetLastError() }),
    }
  }

  /// `WSAGetLastError` for the current thread (to classify would-block/interrupted before mapping).
  fn last_code() -> i32 {
    // SAFETY: a pure query of thread-local last-error state.
    unsafe { WSAGetLastError() }
  }

  impl Socket {
    /// The readiness handle a `crate::readiness` future registers. A Winsock `SOCKET` is pointer-width
    /// but a kernel handle-table value that fits in a positive `i32` in practice; the readiness seam
    /// (and the AFD reactor that reconstructs it) carry it as that `i32`, the width a Unix fd uses.
    pub(crate) fn raw_id(&self) -> i32 {
      // The low 32 bits of the socket, reinterpreted as `i32` bit-for-bit — a checked narrowing (the
      // socket fits) then a bit-preserving reinterpret, so the AFD reactor's `raw as u32 as SOCKET`
      // reconstructs the same handle. No lossy `as` cast.
      let low = u32::try_from(self.socket).unwrap_or(u32::MAX);
      i32::from_ne_bytes(low.to_ne_bytes())
    }
  }

  /// Creates a non-blocking INET datagram socket that no child process inherits and whose address no other socket may
  /// share ([`exclusive_socket`]): without `SO_EXCLUSIVEADDRUSE` another process could bind a fleet node's port with
  /// `SO_REUSEADDR` and take its datagrams, and an inheritable socket outlives the daemon in any child it starts.
  /// Until 2026-10-26 this was `socket()`, which gives neither.
  pub(crate) fn dgram_socket() -> Result<Socket, RtError> {
    let socket = exclusive_socket(SOCK_DGRAM, IPPROTO_UDP, "WSASocketW(DGRAM)")?;
    set_dont_fragment(&socket)?;
    ignore_earlier_datagrams_errors(&socket)?;
    Ok(socket)
  }

  /// Turns off Windows' report of an earlier datagram's ICMP error on a datagram socket's next receive
  /// (`SIO_UDP_CONNRESET`, port unreachable, and `SIO_UDP_NETRESET`, time to live expired; each takes a `BOOL`, and
  /// `FALSE` turns the report off: Microsoft Learn, "Winsock IOCTLs"). With either on, one send to a peer that has
  /// gone (a fleet node restarting, a probe of a closed port) fails the socket's next `recvfrom` with WSAECONNRESET or
  /// WSAENETRESET, which names no error of the datagram being received. Linux and macOS report no ICMP error to an
  /// unconnected socket, and the fleet's sockets are all unconnected, so this makes Windows behave as they do. Until
  /// 2026-11-06 both were on: conformance run 42150662467's three-node fleet never formed on windows-latest, its
  /// handshakes' `recvfrom` failing 10054.
  fn ignore_earlier_datagrams_errors(socket: &Socket) -> Result<(), RtError> {
    /// Format: the Win32 `BOOL` that turns a report off.
    const OFF: u32 = 0;
    for (code, call) in [
      (SIO_UDP_CONNRESET, "WSAIoctl(SIO_UDP_CONNRESET)"),
      (SIO_UDP_NETRESET, "WSAIoctl(SIO_UDP_NETRESET)"),
    ] {
      let off = OFF;
      let mut returned = 0u32;
      // SAFETY: the input is a live `BOOL` passed with its own length and no output is asked; with no OVERLAPPED
      // the call is done with both before it returns.
      let rc = unsafe {
        WSAIoctl(
          socket.socket,
          code,
          (&raw const off).cast(),
          u32::try_from(size_of::<u32>()).unwrap_or(0),
          std::ptr::null_mut(),
          0,
          &raw mut returned,
          std::ptr::null_mut(),
          None,
        )
      };
      if rc == SOCKET_ERROR {
        return Err(last(call));
      }
    }
    Ok(())
  }

  /// Creates a non-blocking INET socket of `kind` over `protocol` that no child process inherits
  /// (`WSA_FLAG_NO_HANDLE_INHERIT`, Unix's close-on-exec, set as the socket is made so no concurrent process start can
  /// take a copy) and whose address no other socket may share (`SO_EXCLUSIVEADDRUSE`, set before any bind, which is
  /// when Windows takes it: Microsoft Learn, "Using SO_REUSEADDR and SO_EXCLUSIVEADDRUSE"). `WSA_FLAG_OVERLAPPED` is
  /// what `socket()` gives every socket; nothing here issues overlapped I/O on it, the AFD reactor polls its base
  /// handle. `call` names the creation in a refusal.
  fn exclusive_socket(kind: i32, protocol: i32, call: &'static str) -> Result<Socket, RtError> {
    ensure_started()?;
    // SAFETY: a plain socket creation with no protocol record or group; checked against INVALID_SOCKET.
    let raw = unsafe {
      WSASocketW(
        i32::from(AF_INET),
        kind,
        protocol,
        std::ptr::null(),
        0,
        WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
      )
    };
    if raw == INVALID_SOCKET {
      return Err(last(call));
    }
    let socket = Socket { socket: raw };
    set_nonblocking(&socket)?;
    set_int(
      &socket,
      SOL_SOCKET,
      SO_EXCLUSIVEADDRUSE,
      1,
      "setsockopt(SO_EXCLUSIVEADDRUSE)",
    )?;
    Ok(socket)
  }

  /// Puts `socket` in non-blocking mode (`FIONBIO`), as every socket this seam drives must be.
  fn set_nonblocking(socket: &Socket) -> Result<(), RtError> {
    let mut nonblocking: u32 = 1;
    // SAFETY: FIONBIO takes one u32 by pointer; a live local suffices.
    if unsafe { ioctlsocket(socket.socket, FIONBIO, &mut nonblocking) } == SOCKET_ERROR {
      return Err(last("ioctlsocket(FIONBIO)"));
    }
    Ok(())
  }

  /// Sets the don't-fragment bit on every datagram the socket sends (`IP_DONTFRAGMENT`; RFC 8899 §3 — see
  /// the Unix arms), so a path-MTU probe that is too large is dropped rather than fragmented.
  fn set_dont_fragment(socket: &Socket) -> Result<(), RtError> {
    let on: i32 = 1;
    let len = i32::try_from(std::mem::size_of::<i32>()).unwrap_or(i32::MAX);
    // SAFETY: `IP_DONTFRAGMENT` takes a DWORD-sized `int`; the pointer and length name one live local.
    let outcome = unsafe {
      setsockopt(
        socket.socket,
        IPPROTO_IP,
        IP_DONTFRAGMENT,
        (&raw const on).cast::<u8>(),
        len,
      )
    };
    if outcome == SOCKET_ERROR {
      return Err(last("setsockopt(IP_DONTFRAGMENT)"));
    }
    Ok(())
  }

  /// One `int`-valued `SOL_SOCKET` option of `socket` (`SO_RCVBUF`, `SO_TYPE`); `call` names the query in a
  /// refusal.
  fn int_option(socket: &Socket, option: i32, call: &'static str) -> Result<i32, RtError> {
    let mut value: i32 = 0;
    // The option is an `int`: its length is that type's size, which always fits an `i32`.
    let mut len: i32 = i32::try_from(std::mem::size_of::<i32>()).unwrap_or(i32::MAX);
    // SAFETY: the option is an `int`; the out pointer and its length name one live local `i32`.
    let outcome = unsafe {
      getsockopt(
        socket.socket,
        SOL_SOCKET,
        option,
        (&raw mut value).cast::<u8>(),
        &raw mut len,
      )
    };
    if outcome == SOCKET_ERROR {
      return Err(last(call));
    }
    Ok(value)
  }

  /// The socket's kernel receive buffer (`SO_RCVBUF`) in bytes.
  pub(crate) fn recv_buffer_bytes(socket: &Socket) -> Result<usize, RtError> {
    let bytes = int_option(socket, SO_RCVBUF, "getsockopt(SO_RCVBUF)")?;
    usize::try_from(bytes).map_err(|_| last("getsockopt(SO_RCVBUF)"))
  }

  /// A `SOCKADDR_IN` for `addr` (network byte order for the port and address, as the wire wants).
  fn sockaddr(addr: SocketAddrV4) -> SOCKADDR_IN {
    SOCKADDR_IN {
      sin_family: AF_INET,
      sin_port: addr.port().to_be(),
      sin_addr: IN_ADDR {
        S_un: IN_ADDR_0 {
          // The octets in memory order [a, b, c, d] are already network order.
          S_addr: u32::from_ne_bytes(addr.ip().octets()),
        },
      },
      sin_zero: [0; 8],
    }
  }

  /// The `SocketAddrV4` a filled `SOCKADDR_IN` names (the inverse of [`sockaddr`]).
  fn from_sockaddr(raw: &SOCKADDR_IN) -> SocketAddrV4 {
    // SAFETY: reading the `S_addr` arm of the address union — a plain `u32`, always initialized.
    let addr_bytes = unsafe { raw.sin_addr.S_un.S_addr }.to_ne_bytes();
    SocketAddrV4::new(
      Ipv4Addr::new(addr_bytes[0], addr_bytes[1], addr_bytes[2], addr_bytes[3]),
      u16::from_be(raw.sin_port),
    )
  }

  /// An already-bound OS socket the caller hands over (the socket-activation shape): the port was never
  /// released between the caller's bind and this adoption, so nothing can take it in between. Refused
  /// unless it is a datagram socket; made non-blocking, and taken out of every child's inheritance, like one
  /// this seam created. Its sharing is its creator's: `SO_EXCLUSIVEADDRUSE` takes effect only before a bind, so a
  /// supervisor handing a port over sets it on the socket it binds.
  pub(crate) fn adopt(owned: OwnedDatagram) -> Result<Socket, RtError> {
    ensure_started()?;
    let Ok(raw) = SOCKET::try_from(owned.into_raw_socket()) else {
      return Err(RtError::DriverRefused {
        call: "adopt(SOCKET)",
        code: None,
      });
    };
    // Owned from here: the drop closes it once, on every refusal below too.
    let socket = Socket { socket: raw };
    let kind = int_option(&socket, SO_TYPE, "getsockopt(SO_TYPE)")?;
    if kind != SOCK_DGRAM {
      return Err(RtError::DriverRefused {
        call: "adopt(SO_TYPE)",
        code: Some(kind),
      });
    }
    not_inherited(&socket)?;
    set_nonblocking(&socket)?;
    set_dont_fragment(&socket)?;
    ignore_earlier_datagrams_errors(&socket)?;
    Ok(socket)
  }

  /// The owned OS handle [`adopt`] takes: a Winsock socket.
  pub(crate) type OwnedDatagram = std::os::windows::io::OwnedSocket;

  pub(crate) fn bind(socket: &Socket, addr: SocketAddrV4) -> Result<(), RtError> {
    let sa = sockaddr(addr);
    // SAFETY: `sa` is a live SOCKADDR_IN of the given length, passed as the generic SOCKADDR.
    let rc = unsafe {
      ws_bind(
        socket.socket,
        std::ptr::addr_of!(sa).cast::<SOCKADDR>(),
        i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0),
      )
    };
    if rc == SOCKET_ERROR {
      Err(last("bind"))
    } else {
      Ok(())
    }
  }

  pub(crate) fn local_addr(socket: &Socket) -> Result<SocketAddrV4, RtError> {
    // SAFETY: an all-zero SOCKADDR_IN is a valid empty address getsockname fills.
    let mut sa: SOCKADDR_IN = unsafe { std::mem::zeroed() };
    let mut len = i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0);
    // SAFETY: getsockname writes up to `len` bytes into `sa` and the actual length back into `len`.
    let rc = unsafe {
      getsockname(
        socket.socket,
        std::ptr::addr_of_mut!(sa).cast::<SOCKADDR>(),
        &mut len,
      )
    };
    if rc == SOCKET_ERROR {
      return Err(last("getsockname"));
    }
    Ok(from_sockaddr(&sa))
  }

  pub(crate) fn recv_from(
    socket: &Socket,
    buf: &mut [u8],
  ) -> Result<Io<(usize, SocketAddrV4)>, RtError> {
    let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
    // SAFETY: an all-zero SOCKADDR_IN is a valid empty address recvfrom fills.
    let mut from: SOCKADDR_IN = unsafe { std::mem::zeroed() };
    let mut from_len = i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0);
    // SAFETY: recvfrom writes up to `len` bytes into `buf` and the sender into `from`/`from_len`.
    let rc = unsafe {
      ws_recvfrom(
        socket.socket,
        buf.as_mut_ptr(),
        len,
        0,
        std::ptr::addr_of_mut!(from).cast::<SOCKADDR>(),
        &mut from_len,
      )
    };
    if rc == SOCKET_ERROR {
      return Ok(match last_code() {
        WSAEWOULDBLOCK => Io::WouldBlock,
        WSAEINTR => Io::Interrupted,
        _ => return Err(last("recvfrom")),
      });
    }
    Ok(Io::Ready((
      usize::try_from(rc).unwrap_or(0),
      from_sockaddr(&from),
    )))
  }

  pub(crate) fn send_to(
    socket: &Socket,
    buf: &[u8],
    addr: SocketAddrV4,
  ) -> Result<Io<usize>, RtError> {
    let sa = sockaddr(addr);
    let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
    // SAFETY: sendto reads `len` bytes from `buf` and the destination from `sa`.
    let rc = unsafe {
      ws_sendto(
        socket.socket,
        buf.as_ptr(),
        len,
        0,
        std::ptr::addr_of!(sa).cast::<SOCKADDR>(),
        i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0),
      )
    };
    if rc == SOCKET_ERROR {
      return Ok(match last_code() {
        WSAEWOULDBLOCK => Io::WouldBlock,
        WSAEINTR => Io::Interrupted,
        _ => return Err(last("sendto")),
      });
    }
    Ok(Io::Ready(usize::try_from(rc).unwrap_or(0)))
  }

  // ---------------------------------------------------------------------------- streams (TCP)

  /// The owned OS handle a stream or a listener is handed over as: a Winsock socket.
  pub(crate) type OwnedStream = std::os::windows::io::OwnedSocket;

  /// Sets one `int`-valued option of `socket` at `level`; `call` names it in a refusal.
  fn set_int(
    socket: &Socket,
    level: i32,
    option: i32,
    value: i32,
    call: &'static str,
  ) -> Result<(), RtError> {
    let len = i32::try_from(std::mem::size_of::<i32>()).unwrap_or(i32::MAX);
    // SAFETY: the option is an `int`; the pointer and length name one live local `i32`, and the socket is this
    // value's, open for the call.
    let outcome = unsafe {
      setsockopt(
        socket.socket,
        level,
        option,
        (&raw const value).cast::<u8>(),
        len,
      )
    };
    if outcome == SOCKET_ERROR {
      return Err(last(call));
    }
    Ok(())
  }

  /// Takes `socket` out of every child process's inheritance (`HANDLE_FLAG_INHERIT` off): Windows' close-on-exec. A
  /// socket made with `WSA_FLAG_NO_HANDLE_INHERIT` starts so; an accepted or adopted one is cleared here, as Rust's
  /// standard library clears each accepted socket.
  fn not_inherited(socket: &Socket) -> Result<(), RtError> {
    // SAFETY: changes one flag of a socket this value owns; a base provider's socket is a kernel handle, the shape
    // `crate::afd` registers it in.
    if unsafe { SetHandleInformation(socket.socket as HANDLE, HANDLE_FLAG_INHERIT, 0) } == 0 {
      return Err(RtError::os("SetHandleInformation(socket)"));
    }
    Ok(())
  }

  /// Creates a non-blocking INET stream socket that no child process inherits and whose address no other socket may
  /// share ([`exclusive_socket`]): without `SO_EXCLUSIVEADDRUSE` another process could bind a listener's port with
  /// `SO_REUSEADDR` and take its connections.
  pub(crate) fn stream_socket() -> Result<Socket, RtError> {
    exclusive_socket(SOCK_STREAM, IPPROTO_TCP, "WSASocketW(STREAM)")
  }

  /// No-op on Windows: listeners are bound exclusively (`SO_EXCLUSIVEADDRUSE`) and shared across shards via
  /// [`clone_listener`] (`WSADuplicateSocketW`).
  pub(crate) fn set_reuseport(_socket: &Socket) -> Result<(), RtError> {
    Ok(())
  }

  pub(crate) fn listen(socket: &Socket, backlog: i32) -> Result<(), RtError> {
    // SAFETY: a listen on a bound socket this value owns.
    if unsafe { ws_listen(socket.socket, backlog) } == SOCKET_ERROR {
      return Err(last("listen"));
    }
    Ok(())
  }

  /// Whether a Winsock `accept` error means only that the queued peer reset or aborted before
  /// being dequeued: the listener stays healthy and retries the next connection.
  fn accept_peer_aborted(code: i32) -> bool {
    matches!(code, WSAECONNRESET | WSAECONNABORTED | WSAENETRESET)
  }

  /// Whether configuring an accepted Winsock client socket (`setsockopt(TCP_NODELAY)`) failed
  /// solely because the peer already aborted/closed: drop that dead client without killing the
  /// listener.
  fn accepted_peer_gone(code: i32) -> bool {
    matches!(
      code,
      WSAEINVAL | WSAECONNRESET | WSAENOTCONN | WSAECONNABORTED | WSAENETRESET
    )
  }

  /// The next pending connection on `listener`, made ready to serve ([`prepared`]). A peer that
  /// aborted in the backlog is dropped and reported as [`Io::Interrupted`] so the listener keeps
  /// serving healthy peers.
  pub(crate) fn accept(listener: &Socket) -> Result<Io<Socket>, RtError> {
    // SAFETY: an accept on a listening socket this value owns, asking for no peer address.
    let raw = unsafe { ws_accept(listener.socket, std::ptr::null_mut(), std::ptr::null_mut()) };
    if raw == INVALID_SOCKET {
      return Ok(match last_code() {
        WSAEWOULDBLOCK => Io::WouldBlock,
        WSAEINTR => Io::Interrupted,
        code if accept_peer_aborted(code) => Io::Interrupted,
        _ => return Err(last("accept")),
      });
    }
    let socket = Socket { socket: raw };
    not_inherited(&socket)?;
    set_nonblocking(&socket)?;
    match set_nodelay(&socket) {
      Ok(()) => Ok(Io::Ready(socket)),
      Err(RtError::DriverRefused {
        code: Some(code), ..
      }) if accepted_peer_gone(code) => Ok(Io::Interrupted),
      Err(error) => Err(error),
    }
  }

  /// Begins `socket`'s connection to `addr`: `Ready` when it connected at once, `WouldBlock` while the handshake runs
  /// (Winsock answers a non-blocking connect under way `WSAEWOULDBLOCK`, its `EINPROGRESS`), when the caller awaits
  /// writability (the AFD reactor's writable edge includes `AFD_POLL_CONNECT_FAIL`) and then asks [`connected`].
  pub(crate) fn connect(socket: &Socket, addr: SocketAddrV4) -> Result<Io<()>, RtError> {
    let sa = sockaddr(addr);
    // SAFETY: `sa` is a live SOCKADDR_IN of the given length, passed as the generic SOCKADDR.
    let rc = unsafe {
      ws_connect(
        socket.socket,
        std::ptr::addr_of!(sa).cast::<SOCKADDR>(),
        i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0),
      )
    };
    if rc == SOCKET_ERROR {
      return match last_code() {
        WSAEWOULDBLOCK => Ok(Io::WouldBlock),
        _ => Err(last("connect")),
      };
    }
    Ok(Io::Ready(()))
  }

  /// How a handshake that ran ended: the socket's pending error (`SO_ERROR`), a refused connection among them.
  pub(crate) fn connected(socket: &Socket) -> Result<(), RtError> {
    let error = int_option(socket, SO_ERROR, "getsockopt(SO_ERROR)")?;
    if error != 0 {
      return Err(RtError::DriverRefused {
        call: "connect",
        code: Some(error),
      });
    }
    Ok(())
  }

  /// `TCP_NODELAY` (`crate::tcp` says why every stream here wants it).
  pub(crate) fn set_nodelay(socket: &Socket) -> Result<(), RtError> {
    set_int(
      socket,
      IPPROTO_TCP,
      TCP_NODELAY,
      1,
      "setsockopt(TCP_NODELAY)",
    )
  }

  /// One non-blocking `recv` of up to `buf.len()` bytes with `flags`, classified; `call` names it in a refusal.
  fn receive(
    socket: &Socket,
    buf: &mut [u8],
    flags: i32,
    call: &'static str,
  ) -> Result<Io<usize>, RtError> {
    let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
    // SAFETY: recv writes at most `len` bytes into `buf`, which this call borrows mutably.
    let rc = unsafe { ws_recv(socket.socket, buf.as_mut_ptr(), len, flags) };
    if rc == SOCKET_ERROR {
      return Ok(match last_code() {
        WSAEWOULDBLOCK => Io::WouldBlock,
        WSAEINTR => Io::Interrupted,
        _ => return Err(last(call)),
      });
    }
    Ok(Io::Ready(usize::try_from(rc).unwrap_or(0)))
  }

  pub(crate) fn read(socket: &Socket, buf: &mut [u8]) -> Result<Io<usize>, RtError> {
    receive(socket, buf, 0, "recv")
  }

  /// The bytes at the head of the receive queue copied into `buf`, left queued (`MSG_PEEK`).
  pub(crate) fn peek(socket: &Socket, buf: &mut [u8]) -> Result<Io<usize>, RtError> {
    receive(socket, buf, MSG_PEEK, "recv(MSG_PEEK)")
  }

  /// Up to `into.len()` bytes consumed from the head of the receive queue, copied into `into` and dropped (Winsock
  /// has no `MSG_TRUNC` for TCP).
  pub(crate) fn discard(socket: &Socket, into: &mut [u8]) -> Result<Io<usize>, RtError> {
    receive(socket, into, 0, "recv(discard)")
  }

  pub(crate) fn write(socket: &Socket, buf: &[u8]) -> Result<Io<usize>, RtError> {
    let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
    // SAFETY: send reads at most `len` bytes from `buf`, which this call borrows.
    let rc = unsafe { ws_send(socket.socket, buf.as_ptr(), len, 0) };
    if rc == SOCKET_ERROR {
      return Ok(match last_code() {
        WSAEWOULDBLOCK => Io::WouldBlock,
        WSAENOBUFS => Io::NoBufs,
        WSAEINTR => Io::Interrupted,
        _ => return Err(last("send")),
      });
    }
    Ok(Io::Ready(usize::try_from(rc).unwrap_or(0)))
  }

  /// One gathering send of `slices` (`WSASend` with no `OVERLAPPED`, so it completes or refuses before it returns). A
  /// slice longer than a `WSABUF` holds offers its first `u32::MAX` bytes: the count sent says how far it went, which
  /// is all a caller reads.
  pub(crate) fn write_vectored(
    socket: &Socket,
    slices: &[std::io::IoSlice<'_>],
  ) -> Result<Io<usize>, RtError> {
    let buffers: Vec<WSABUF> = slices
      .iter()
      .map(|slice| WSABUF {
        len: u32::try_from(slice.len()).unwrap_or(u32::MAX),
        buf: slice.as_ptr().cast_mut(),
      })
      .collect();
    let count = u32::try_from(buffers.len()).unwrap_or(u32::MAX);
    let mut sent = 0u32;
    // SAFETY: `buffers` describes `count` live slices the caller borrows for the call, which WSASend reads alone; with
    // no OVERLAPPED the call is done with them before it returns.
    let rc = unsafe {
      WSASend(
        socket.socket,
        buffers.as_ptr(),
        count,
        &raw mut sent,
        0,
        std::ptr::null_mut(),
        None,
      )
    };
    if rc == SOCKET_ERROR {
      return Ok(match last_code() {
        WSAEWOULDBLOCK => Io::WouldBlock,
        WSAENOBUFS => Io::NoBufs,
        WSAEINTR => Io::Interrupted,
        _ => return Err(last("WSASend")),
      });
    }
    Ok(Io::Ready(usize::try_from(sent).unwrap_or(0)))
  }

  const _: () = assert!(super::WINSOCK_ENOBUFS == WSAENOBUFS);

  /// Probes this host's maximum accepted `SO_SNDBUF` size on an ephemeral Winsock stream socket
  /// (zero new `unsafe`, zero magic ceilings), bounded above by `upper_bound` so Winsock never
  /// probes up to `i32::MAX` and cached lock-free without latching transient errors or poisoning
  /// later larger bounds.
  pub(crate) fn probed_max_sockbuf_bytes(upper_bound: usize) -> usize {
    static CEILING: super::SockbufCeilingCache = super::SockbufCeilingCache::new();
    super::cached_sockbuf_ceiling(&CEILING, upper_bound, |bound| {
      let Ok(socket) = stream_socket() else {
        return 0;
      };
      let Ok(send0) = int_option(&socket, SO_SNDBUF, "getsockopt(SO_SNDBUF)") else {
        return 0;
      };
      let initial = usize::try_from(send0).unwrap_or(0);
      super::probe_sockbuf_ceiling(initial, bound, |candidate| {
        let value = i32::try_from(candidate).ok()?;
        set_int(
          &socket,
          SOL_SOCKET,
          SO_SNDBUF,
          value,
          "setsockopt(SO_SNDBUF)",
        )
        .ok()?;
        usize::try_from(int_option(&socket, SO_SNDBUF, "getsockopt(SO_SNDBUF)").ok()?).ok()
      })
    })
  }

  /// Sets only `SO_SNDBUF` to `buffer_bytes` and reads it back, refused where `buffer_bytes`
  /// exceeds `i32::MAX` or where Windows kept less.
  pub(crate) fn reserve_send_buffer(socket: &Socket, buffer_bytes: usize) -> Result<(), RtError> {
    let value = super::checked_win_sockbuf_len(buffer_bytes, "setsockopt(SO_SNDBUF)")?;
    set_int(
      socket,
      SOL_SOCKET,
      SO_SNDBUF,
      value,
      "setsockopt(SO_SNDBUF)",
    )?;
    let send = int_option(socket, SO_SNDBUF, "getsockopt(SO_SNDBUF)")?;
    if send < value {
      return Err(RtError::DriverRefused {
        call: "setsockopt(SO_SNDBUF)",
        code: Some(WSAENOBUFS),
      });
    }
    Ok(())
  }

  /// Both buffers set to `buffer_bytes` and read back, refused where `buffer_bytes` exceeds
  /// `i32::MAX` or where Windows kept less, as on the BSDs.
  pub(crate) fn reserve_buffers(socket: &Socket, buffer_bytes: usize) -> Result<(), RtError> {
    let value = super::checked_win_sockbuf_len(buffer_bytes, "setsockopt(SO_SNDBUF/SO_RCVBUF)")?;
    set_int(
      socket,
      SOL_SOCKET,
      SO_SNDBUF,
      value,
      "setsockopt(SO_SNDBUF)",
    )?;
    set_int(
      socket,
      SOL_SOCKET,
      SO_RCVBUF,
      value,
      "setsockopt(SO_RCVBUF)",
    )?;
    let send = int_option(socket, SO_SNDBUF, "getsockopt(SO_SNDBUF)")?;
    let receive = int_option(socket, SO_RCVBUF, "getsockopt(SO_RCVBUF)")?;
    if send < value || receive < value {
      return Err(RtError::DriverRefused {
        call: "setsockopt(SO_SNDBUF/SO_RCVBUF)",
        code: Some(WSAENOBUFS),
      });
    }
    Ok(())
  }

  /// Never on Windows: a non-blocking send on a stream socket may take "between 1 and the requested length" bytes
  /// (Microsoft Learn, `send`), and Winsock keeps no send low-water mark that would make it all or none.
  pub(crate) fn make_sends_whole(_socket: &Socket, _record_bytes: usize) -> Result<bool, RtError> {
    Ok(false)
  }

  /// No count on Windows (A-550): no anchor holds a Windows connection across a restart (`docs/wip/platforms.md`,
  /// gap 2), so nothing judges one.
  pub(crate) fn bytes_handed(_socket: &Socket) -> Result<Option<u64>, RtError> {
    Ok(None)
  }

  /// Sets the receive low-water mark (`SO_RCVLOWAT`) to `bytes` and reads it back. Microsoft Learn says Windows' TCP
  /// provider refuses the option (`WSAEINVAL` since Vista); Windows' own answer is what the caller gets, typed.
  pub(crate) fn want_bytes(socket: &Socket, bytes: usize) -> Result<(), RtError> {
    let value = i32::try_from(bytes.max(1)).unwrap_or(i32::MAX);
    set_int(
      socket,
      SOL_SOCKET,
      SO_RCVLOWAT,
      value,
      "setsockopt(SO_RCVLOWAT)",
    )?;
    let kept = int_option(socket, SO_RCVLOWAT, "getsockopt(SO_RCVLOWAT)")?;
    if kept < value {
      return Err(RtError::DriverRefused {
        call: "setsockopt(SO_RCVLOWAT)",
        code: Some(WSAENOBUFS),
      });
    }
    Ok(())
  }

  /// Whether the connection is still established, from Windows' own record of it ([`tcp_info`]): its state is
  /// `TCPSTATE_ESTABLISHED`.
  pub(crate) fn established(socket: &Socket) -> Result<bool, RtError> {
    Ok(tcp_info(socket)?.State == TCPSTATE_ESTABLISHED)
  }

  /// The connection's round trip as Windows measured it ([`tcp_info`]'s `RttUs`, microseconds).
  pub(crate) fn round_trip(socket: &Socket) -> Result<crate::tcp::RoundTrip, RtError> {
    Ok(crate::tcp::RoundTrip {
      ns: u64::from(tcp_info(socket)?.RttUs).saturating_mul(super::MICROSECOND_NS),
      resolution_ns: super::MICROSECOND_NS,
    })
  }

  /// Windows' own record of the connection (`SIO_TCP_INFO`, version 0, Windows 10 1703 and later).
  fn tcp_info(socket: &Socket) -> Result<TCP_INFO_v0, RtError> {
    let version: u32 = 0;
    let mut info = TCP_INFO_v0::default();
    let mut returned = 0u32;
    // SAFETY: the version is a live DWORD in and the record a live TCP_INFO_v0 out, each passed with its own length;
    // with no OVERLAPPED the call is done with both before it returns.
    let rc = unsafe {
      WSAIoctl(
        socket.socket,
        SIO_TCP_INFO,
        (&raw const version).cast(),
        u32::try_from(size_of::<u32>()).unwrap_or(0),
        (&raw mut info).cast(),
        u32::try_from(size_of::<TCP_INFO_v0>()).unwrap_or(0),
        &raw mut returned,
        std::ptr::null_mut(),
        None,
      )
    };
    if rc == SOCKET_ERROR {
      return Err(last("WSAIoctl(SIO_TCP_INFO)"));
    }
    Ok(info)
  }

  /// Ends both directions of the connection, whoever else holds a copy of the socket.
  pub(crate) fn shutdown(socket: &Socket) -> Result<(), RtError> {
    shutdown_directions(socket, SD_BOTH, "shutdown")
  }

  /// Ends this side's sending (`SD_SEND`) and keeps its receiving: the peer reads end of stream after every byte sent.
  pub(crate) fn shutdown_write(socket: &Socket) -> Result<(), RtError> {
    shutdown_directions(socket, SD_SEND, "shutdown(SD_SEND)")
  }

  /// Shuts down the directions `how` names (`SD_BOTH`, `SD_SEND`) of `socket`; `call` names it in a refusal.
  fn shutdown_directions(socket: &Socket, how: i32, call: &'static str) -> Result<(), RtError> {
    // SAFETY: a shutdown of a socket this value owns, open for the call.
    if unsafe { ws_shutdown(socket.socket, how) } == SOCKET_ERROR {
      return Err(last(call));
    }
    Ok(())
  }

  /// A socket handed over, refused unless it is a stream socket; owned from here, no child inherits it, non-blocking.
  fn adopt_stream_socket(owned: OwnedStream) -> Result<Socket, RtError> {
    ensure_started()?;
    let Ok(raw) = SOCKET::try_from(owned.into_raw_socket()) else {
      return Err(RtError::DriverRefused {
        call: "adopt(SOCKET)",
        code: None,
      });
    };
    // Owned from here: the drop closes it once, on every refusal below too.
    let socket = Socket { socket: raw };
    let kind = int_option(&socket, SO_TYPE, "getsockopt(SO_TYPE)")?;
    if kind != SOCK_STREAM {
      return Err(RtError::DriverRefused {
        call: "adopt(SO_TYPE)",
        code: Some(kind),
      });
    }
    not_inherited(&socket)?;
    set_nonblocking(&socket)?;
    Ok(socket)
  }

  /// A listening socket handed over (a supervisor's), made ready as one this seam made.
  pub(crate) fn adopt_listener(owned: OwnedStream) -> Result<Socket, RtError> {
    adopt_stream_socket(owned)
  }

  /// A connected stream handed over (from another shard, or another process), made ready to serve.
  pub(crate) fn adopt_stream(owned: OwnedStream) -> Result<Socket, RtError> {
    let socket = adopt_stream_socket(owned)?;
    set_nodelay(&socket)?;
    Ok(socket)
  }

  /// Gives up the socket: the counterpart to the adoptions.
  pub(crate) fn into_owned(socket: Socket) -> OwnedStream {
    let socket = std::mem::ManuallyDrop::new(socket);
    // A `SOCKET` is pointer-width and a raw socket 64 bits, so the widening keeps every bit on every target Rust
    // builds for Windows.
    let raw = socket.socket as std::os::windows::io::RawSocket;
    // SAFETY: the socket this value owned, whose drop never runs (`ManuallyDrop`), so the returned owner closes it
    // once.
    unsafe { std::os::windows::io::OwnedSocket::from_raw_socket(raw) }
  }

  /// Encodes a Winsock protocol duplicate of raw socket `raw` for `process` (`WSADuplicateSocketW`).
  fn duplicate_socket_raw(raw: SOCKET, process: u32) -> Result<Vec<u8>, RtError> {
    use windows_sys::Win32::Networking::WinSock::{WSADuplicateSocketW, WSAPROTOCOL_INFOW};
    ensure_started()?;
    let mut record = WSAPROTOCOL_INFOW::default();
    // SAFETY: `raw` is the caller's live socket, borrowed for the call; `record` is a plain-data record this frame
    // owns, which the call fills; a refusal is checked before it is read.
    if unsafe { WSADuplicateSocketW(raw, process, &raw mut record) } == SOCKET_ERROR {
      return Err(last("WSADuplicateSocketW"));
    }
    Ok(super::share::encode(&record))
  }

  /// Duplicates a listening socket for another shard of this same process, so every shard can accept in parallel
  /// off one bound or anchor-shared listener.
  pub(crate) fn clone_listener(socket: &Socket) -> Result<Socket, RtError> {
    let share = duplicate_socket_raw(socket.socket, std::process::id())?;
    adopt_share(&share)
  }

  /// A listener's share with process `process` (A-748): Winsock's protocol record of an explicit duplicate of the
  /// listening socket made for that process alone (`WSADuplicateSocketW`), in [`super::share::encode`]'s bytes. The
  /// listener stays the caller's; the share names a duplicate that process makes into its own socket with
  /// [`adopt_share`], never an inherited handle (A-183: no Windows socket is inherited or shared by inheritance).
  pub(crate) fn share_listener(owned: &OwnedStream, process: u32) -> Result<Vec<u8>, RtError> {
    use std::os::windows::io::AsRawSocket;
    let Ok(raw) = SOCKET::try_from(owned.as_raw_socket()) else {
      return Err(RtError::DriverRefused {
        call: "WSADuplicateSocketW(SOCKET)",
        code: None,
      });
    };
    duplicate_socket_raw(raw, process)
  }

  /// The listener a share names ([`share_listener`], made for this process): its socket made from the protocol record
  /// (`WSASocketW` with `FROM_PROTOCOL_INFO`), kept from this process's children, non-blocking, as an adopted listener
  /// is. A share made for another process, or one already made into a socket, is refused by Winsock, typed.
  pub(crate) fn adopt_share(share: &[u8]) -> Result<Socket, RtError> {
    use windows_sys::Win32::Networking::WinSock::FROM_PROTOCOL_INFO;
    ensure_started()?;
    let record = super::share::decode(share).ok_or(RtError::DriverRefused {
      call: "adopt(listener share)",
      code: None,
    })?;
    // SAFETY: `record` is a whole protocol record this frame owns, borrowed for the call; Winsock reads it and makes a
    // new socket, checked against INVALID_SOCKET.
    let raw = unsafe {
      WSASocketW(
        FROM_PROTOCOL_INFO,
        FROM_PROTOCOL_INFO,
        FROM_PROTOCOL_INFO,
        &raw const record,
        0,
        WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
      )
    };
    if raw == INVALID_SOCKET {
      return Err(last("WSASocketW(FROM_PROTOCOL_INFO)"));
    }
    let socket = Socket { socket: raw };
    let kind = int_option(&socket, SO_TYPE, "getsockopt(SO_TYPE)")?;
    if kind != SOCK_STREAM {
      return Err(RtError::DriverRefused {
        call: "adopt(SO_TYPE)",
        code: Some(kind),
      });
    }
    set_nonblocking(&socket)?;
    Ok(socket)
  }

  /// A send Windows took nothing of without blocking: the stream can take no more (`WSAESHUTDOWN`, Winsock's nearest
  /// to `EPIPE`).
  pub(crate) fn broken_pipe(call: &'static str) -> RtError {
    RtError::DriverRefused {
      call,
      code: Some(WSAESHUTDOWN),
    }
  }

  /// A request the caller's own arguments made impossible (`WSAEINVAL`).
  pub(crate) fn invalid(call: &'static str) -> RtError {
    RtError::DriverRefused {
      call,
      code: Some(WSAEINVAL),
    }
  }

  /// A call that would have had to wait where the caller knew it would not (`WSAEWOULDBLOCK`).
  pub(crate) fn would_block(call: &'static str) -> RtError {
    RtError::DriverRefused {
      call,
      code: Some(WSAEWOULDBLOCK),
    }
  }
}

#[cfg(unix)]
pub(crate) use imp::as_fd;
pub(crate) use imp::{OwnedDatagram, OwnedStream, Socket};
pub(crate) use imp::{
  accept, adopt_listener, adopt_stream, broken_pipe, bytes_handed, clone_listener, connect,
  connected, discard, established, into_owned, invalid, listen, make_sends_whole, peek,
  probed_max_sockbuf_bytes, read, reserve_buffers, reserve_send_buffer, round_trip, set_nodelay,
  set_reuseport, shutdown, shutdown_write, stream_socket, want_bytes, would_block, write,
  write_vectored,
};
pub(crate) use imp::{
  adopt, bind, dgram_socket, local_addr, recv_buffer_bytes, recv_from, send_to,
};
#[cfg(windows)]
pub(crate) use imp::{adopt_share, share_listener};

/// Winsock's protocol record of a duplicated socket (`WSAPROTOCOL_INFOW`, A-748) as bytes and back, field by field in
/// its declared order, each little-endian: 628 bytes. What a supervisor hands the daemon it spawned for each listener
/// it holds, so the record crosses a pipe as plain bytes and is read back whole or refused.
#[cfg(windows)]
mod share {
  use windows_sys::Win32::Networking::WinSock::{WSAPROTOCOL_INFOW, WSAPROTOCOLCHAIN};
  use windows_sys::core::GUID;

  /// Format: the record's length: five words, a GUID (16), a word, the protocol chain (a length and seven entries, 32),
  /// nine signed words, two words and the protocol's name in 256 UTF-16 units (`ws2spi.h`, `WSAPROTOCOL_INFOW`).
  pub(super) const RECORD_BYTES: usize = 628;

  /// `record`'s bytes.
  pub(super) fn encode(record: &WSAPROTOCOL_INFOW) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(RECORD_BYTES);
    for word in [
      record.dwServiceFlags1,
      record.dwServiceFlags2,
      record.dwServiceFlags3,
      record.dwServiceFlags4,
      record.dwProviderFlags,
    ] {
      bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(&record.ProviderId.data1.to_le_bytes());
    bytes.extend_from_slice(&record.ProviderId.data2.to_le_bytes());
    bytes.extend_from_slice(&record.ProviderId.data3.to_le_bytes());
    bytes.extend_from_slice(&record.ProviderId.data4);
    bytes.extend_from_slice(&record.dwCatalogEntryId.to_le_bytes());
    bytes.extend_from_slice(&record.ProtocolChain.ChainLen.to_le_bytes());
    for entry in record.ProtocolChain.ChainEntries {
      bytes.extend_from_slice(&entry.to_le_bytes());
    }
    for signed in [
      record.iVersion,
      record.iAddressFamily,
      record.iMaxSockAddr,
      record.iMinSockAddr,
      record.iSocketType,
      record.iProtocol,
      record.iProtocolMaxOffset,
      record.iNetworkByteOrder,
      record.iSecurityScheme,
    ] {
      bytes.extend_from_slice(&signed.to_le_bytes());
    }
    bytes.extend_from_slice(&record.dwMessageSize.to_le_bytes());
    bytes.extend_from_slice(&record.dwProviderReserved.to_le_bytes());
    for unit in record.szProtocol {
      bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
  }

  /// Reads fixed-width little-endian values off the front of a record's bytes.
  struct Reader<'a>(&'a [u8]);

  impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
      let (head, rest) = self.0.split_first_chunk::<N>()?;
      self.0 = rest;
      Some(*head)
    }
    fn word(&mut self) -> Option<u32> {
      self.take().map(u32::from_le_bytes)
    }
    fn signed(&mut self) -> Option<i32> {
      self.take().map(i32::from_le_bytes)
    }
    fn half(&mut self) -> Option<u16> {
      self.take().map(u16::from_le_bytes)
    }
  }

  /// The record `bytes` hold, none unless they are exactly one record's length.
  pub(super) fn decode(bytes: &[u8]) -> Option<WSAPROTOCOL_INFOW> {
    if bytes.len() != RECORD_BYTES {
      return None;
    }
    let mut reader = Reader(bytes);
    let mut record = WSAPROTOCOL_INFOW {
      dwServiceFlags1: reader.word()?,
      dwServiceFlags2: reader.word()?,
      dwServiceFlags3: reader.word()?,
      dwServiceFlags4: reader.word()?,
      dwProviderFlags: reader.word()?,
      ProviderId: GUID {
        data1: reader.word()?,
        data2: reader.half()?,
        data3: reader.half()?,
        data4: reader.take()?,
      },
      dwCatalogEntryId: reader.word()?,
      ProtocolChain: WSAPROTOCOLCHAIN {
        ChainLen: reader.signed()?,
        ChainEntries: [0; 7],
      },
      ..WSAPROTOCOL_INFOW::default()
    };
    read_tail(&mut reader, &mut record)?;
    Some(record)
  }

  /// The record's fields after its protocol chain's length, read into `record` in order: the chain's entries, the nine
  /// signed fields, the message size and reserved word, and the protocol's name.
  fn read_tail(reader: &mut Reader<'_>, record: &mut WSAPROTOCOL_INFOW) -> Option<()> {
    for entry in &mut record.ProtocolChain.ChainEntries {
      *entry = reader.word()?;
    }
    for signed in [
      &mut record.iVersion,
      &mut record.iAddressFamily,
      &mut record.iMaxSockAddr,
      &mut record.iMinSockAddr,
      &mut record.iSocketType,
      &mut record.iProtocol,
      &mut record.iProtocolMaxOffset,
      &mut record.iNetworkByteOrder,
      &mut record.iSecurityScheme,
    ] {
      *signed = reader.signed()?;
    }
    record.dwMessageSize = reader.word()?;
    record.dwProviderReserved = reader.word()?;
    for unit in &mut record.szProtocol {
      *unit = reader.half()?;
    }
    Some(())
  }

  #[cfg(test)]
  mod tests {
    use super::*;

    /// A-748. Do: encode a record whose every field differs, and decode it; decode a byte short and a byte long.
    /// Expect: the record back field for field, at 628 bytes; both wrong lengths refused.
    #[test]
    fn a_protocol_record_crosses_as_bytes_whole_or_not_at_all() {
      let mut record = WSAPROTOCOL_INFOW {
        dwServiceFlags1: 1,
        dwServiceFlags2: 2,
        dwServiceFlags3: 3,
        dwServiceFlags4: 4,
        dwProviderFlags: 5,
        ProviderId: GUID {
          data1: 6,
          data2: 7,
          data3: 8,
          data4: [9, 10, 11, 12, 13, 14, 15, 16],
        },
        dwCatalogEntryId: 17,
        ProtocolChain: WSAPROTOCOLCHAIN {
          ChainLen: -18,
          ChainEntries: [19, 20, 21, 22, 23, 24, 25],
        },
        iVersion: 26,
        iAddressFamily: 27,
        iMaxSockAddr: 28,
        iMinSockAddr: 29,
        iSocketType: 30,
        iProtocol: 31,
        iProtocolMaxOffset: 32,
        iNetworkByteOrder: 33,
        iSecurityScheme: 34,
        dwMessageSize: 35,
        dwProviderReserved: 36,
        ..WSAPROTOCOL_INFOW::default()
      };
      record.szProtocol[0] = u16::from(b'T');
      record.szProtocol[255] = 0xffff;
      let bytes = encode(&record);
      assert_eq!(bytes.len(), RECORD_BYTES);
      assert_eq!(encode(&decode(&bytes).unwrap()), bytes);
      assert!(decode(&bytes[1..]).is_none());
      let mut long = bytes.clone();
      long.push(0);
      assert!(decode(&long).is_none());
    }
  }
}

#[cfg(test)]
mod sockbuf_tests {
  use super::probe_sockbuf_ceiling;

  /// Wave-13 Card 2 (`probe_sockbuf_ceiling`): do probe a simulated kernel whose ceiling is
  /// `6 MiB` starting from `128 KiB`, a clamped kernel whose ceiling is `256 KiB`, and an
  /// ungrowable `0`-byte initial socket. Expect exact ceiling discovery (`6 MiB`, `256 KiB`, `0`).
  #[test]
  fn probe_sockbuf_ceiling_discovers_power_and_midpoint_bounds() {
    let eight_mib = 8 * 1024 * 1024;
    let six_mib = 6 * 1024 * 1024;
    let found_six = probe_sockbuf_ceiling(128 * 1024, eight_mib, |n| (n <= six_mib).then_some(n));
    assert_eq!(found_six, six_mib);

    let quarter_mib = 256 * 1024;
    let found_quarter =
      probe_sockbuf_ceiling(128 * 1024, eight_mib, |n| (n <= quarter_mib).then_some(n));
    assert_eq!(found_quarter, quarter_mib);

    assert_eq!(probe_sockbuf_ceiling(0, eight_mib, Some), 0);
  }

  /// Wave-13 Card 2 (live BSD/macOS kernel ceiling): do call `reserve_send_buffer` and
  /// `reserve_buffers` at the probed ceiling and past `ceiling * 2` on a real loopback stream
  /// socket. Expect `Ok` up to the probed ceiling (`>= 256 KiB` on macOS loopback) and `Err` past
  /// it.
  #[cfg(all(unix, not(target_os = "linux")))]
  #[test]
  fn reserve_buffers_accepts_probed_ceiling_and_refuses_above() {
    let socket = super::stream_socket().expect("stream socket");
    let ceiling = super::probed_max_sockbuf_bytes(16 * 1024 * 1024);
    assert!(
      ceiling >= 256 * 1024,
      "expected probed kernel sockbuf ceiling >= 256 KiB, got {ceiling}"
    );
    super::reserve_send_buffer(&socket, ceiling).expect("reserve send buffer at probed ceiling");
    super::reserve_buffers(&socket, ceiling).expect("reserve at probed ceiling");
    let over = ceiling.saturating_add(ceiling);
    assert!(
      super::reserve_buffers(&socket, over).is_err(),
      "expected refusal above probed ceiling {ceiling} (asked {over})"
    );
  }

  /// Wave-13 Card 7 R1 Blocker 5: do test that `probe_sockbuf_ceiling` converges within one OS
  /// page of a realistic non-power-of-two BSD ceiling (`7_456_540` B), caps cleanly at an 8 MiB
  /// caller upper bound (never probing up to 1.5 GiB on Windows), and on macOS `reserve_buffers`
  /// accepts a valid `7_000_000`-byte kernel buffer without a false `ENOBUFS`.
  #[test]
  fn w13_7_r1_blocker5_reserve_buffers_and_sockbuf_probe_ceiling() {
    let page = usize::try_from(slates_machine::facts::Facts::page_bytes())
      .unwrap_or(1)
      .max(1);
    let macos_real_ceiling = 7_456_540usize;
    let eight_mib = 8 * 1024 * 1024;
    let refined = probe_sockbuf_ceiling(131_072, eight_mib, |n| {
      (n <= macos_real_ceiling).then_some(n)
    });
    assert!(
      refined <= macos_real_ceiling && macos_real_ceiling.saturating_sub(refined) <= page,
      "expected refined ceiling within one page ({page} B) of {macos_real_ceiling}, got {refined}"
    );
    let capped = probe_sockbuf_ceiling(65_536, eight_mib, Some);
    assert_eq!(
      capped, eight_mib,
      "unbounded probe must cap cleanly at {eight_mib}, got {capped}"
    );
  }

  /// Wave-13 Card 7 R1 Blocker 5 + R2 P3-3 (macOS false `ENOBUFS` check): do probe this host's
  /// live ceiling up to `16 MiB`, verify `reserve_buffers` accepts `ceiling`, and when this host's
  /// `maxsockbuf` permits `>= 7_000_000` bytes verify `7_000_000` succeeds without false `ENOBUFS`.
  #[cfg(target_os = "macos")]
  #[test]
  fn w13_7_r1_blocker5_macos_reserve_buffers_accepts_7mb() {
    let socket = super::stream_socket().expect("stream socket");
    let ceiling = super::probed_max_sockbuf_bytes(16 * 1024 * 1024);
    assert!(
      ceiling > 0,
      "probed macOS sockbuf ceiling must be positive, got {ceiling}"
    );
    super::reserve_buffers(&socket, ceiling)
      .expect("macOS reserve_buffers(probed ceiling) must succeed without false ENOBUFS");
    if ceiling >= 7_000_000 {
      super::reserve_buffers(&socket, 7_000_000)
        .expect("macOS reserve_buffers(7_000_000) must succeed without false ENOBUFS");
    }
  }

  /// Wave-13 Card 7 R2 P2-2: do call `probed_max_sockbuf_bytes(256 KiB)` first, then
  /// `probed_max_sockbuf_bytes(16 MiB)`. Expect: the small first-caller upper bound does NOT
  /// poison the process-wide cache, so the subsequent 16 MiB query discovers the true kernel
  /// ceiling (`> 256 KiB`).
  #[cfg(all(unix, not(target_os = "linux")))]
  #[test]
  fn w13_7_r2_p2_2_small_bound_does_not_poison_probed_sockbuf_ceiling() {
    let small_bound = 256 * 1024;
    let large_bound = 16 * 1024 * 1024;
    let small = super::probed_max_sockbuf_bytes(small_bound);
    assert!(
      small > 0 && small <= small_bound,
      "expected small probe in (0, {small_bound}], got {small}"
    );
    let large = super::probed_max_sockbuf_bytes(large_bound);
    assert!(
      large > small_bound,
      "first caller's small bound ({small_bound}) must not poison subsequent large probe (got {large})"
    );
  }

  /// Wave-13 Card 7 R2 P2-2 (isolated cache state machine, part 1): do probe a fresh
  /// `SockbufCeilingCache` with a transient `0` error, then a caller-capped small bound (`256 KiB`),
  /// a smaller bound (`128 KiB`), and a larger bound (`16 MiB`). Expect: transient `0` never
  /// latches, same/smaller bounds hit cache without re-probing, and a larger bound re-probes past
  /// the prior caller cap to discover the kernel ceiling (`6 MiB`).
  #[test]
  fn w13_7_r2_p2_2_sockbuf_cache_reprobes_on_higher_bound_and_never_latches_zero() {
    use super::{SockbufCeilingCache, cached_sockbuf_ceiling};
    use std::sync::atomic::Ordering;

    let cache = SockbufCeilingCache::new();
    let mut probes = 0usize;
    let kernel_ceiling = 6 * 1024 * 1024;
    let small_bound = 256 * 1024;
    let large_bound = 16 * 1024 * 1024;

    assert_eq!(
      cached_sockbuf_ceiling(&cache, small_bound, |_| {
        probes += 1;
        0
      }),
      0
    );
    assert_eq!((probes, cache.0.load(Ordering::Acquire)), (1, 0));

    assert_eq!(
      cached_sockbuf_ceiling(&cache, small_bound, |b| {
        probes += 1;
        b.min(kernel_ceiling)
      }),
      small_bound
    );
    assert_eq!(
      cached_sockbuf_ceiling(&cache, 128 * 1024, |_| {
        probes += 1;
        kernel_ceiling
      }),
      128 * 1024
    );
    assert_eq!(probes, 2);

    assert_eq!(
      cached_sockbuf_ceiling(&cache, large_bound, |b| {
        probes += 1;
        b.min(kernel_ceiling)
      }),
      kernel_ceiling
    );
    assert_eq!(probes, 3);
  }

  /// Wave-13 Card 7 R2 P2-2 (isolated cache state machine, part 2): do populate a fresh
  /// `SockbufCeilingCache` with a discovered true ceiling (`6 MiB < 16 MiB`), query both `32 MiB`
  /// and `256 KiB`, and attempt a stale concurrent CAS update from a slower `256 KiB` probe.
  /// Expect: zero re-probes for either query, and CAS preserves the discovered true ceiling.
  #[test]
  fn w13_7_r2_p2_2_sockbuf_cache_hits_true_ceiling_and_cas_is_monotonic() {
    use super::{
      SockbufCeilingCache, cached_sockbuf_ceiling, pack_sockbuf_cache,
      should_replace_sockbuf_cache, store_sockbuf_ceiling, unpack_sockbuf_cache,
    };
    use std::sync::atomic::Ordering;

    let cache = SockbufCeilingCache::new();
    let kernel_ceiling = 6 * 1024 * 1024;
    let large_bound = 16 * 1024 * 1024;
    let small_bound = 256 * 1024;

    assert_eq!(
      cached_sockbuf_ceiling(&cache, large_bound, |b| b.min(kernel_ceiling)),
      kernel_ceiling
    );
    let mut extra_probes = 0usize;
    let bigger = cached_sockbuf_ceiling(&cache, 32 * 1024 * 1024, |_| {
      extra_probes += 1;
      0
    });
    let smaller = cached_sockbuf_ceiling(&cache, small_bound, |_| {
      extra_probes += 1;
      0
    });
    assert_eq!(
      (bigger, smaller, extra_probes),
      (kernel_ceiling, small_bound, 0)
    );

    assert!(!should_replace_sockbuf_cache(
      (6 * 1024 * 1024, 16 * 1024 * 1024),
      (256 * 1024, 256 * 1024),
    ));
    let before = unpack_sockbuf_cache(cache.0.load(Ordering::Acquire));
    store_sockbuf_ceiling(&cache, pack_sockbuf_cache(0, 0), (256 * 1024, 256 * 1024));
    assert_eq!(
      unpack_sockbuf_cache(cache.0.load(Ordering::Acquire)),
      before
    );
  }

  /// Wave-13 Card 7 R2 P2-3 (checked Windows socket buffer conversion): do pass valid boundaries
  /// (`0`, `65_536`, `i32::MAX`) and oversized lengths (`i32::MAX + 1`, `usize::MAX`) into
  /// `checked_win_sockbuf_len`. Expect: exact `Ok(i32)` up to `i32::MAX` and typed
  /// `RtError::DriverRefused { call, code: Some(WSAENOBUFS) }` above `i32::MAX` (never silent
  /// clamping).
  #[test]
  fn w13_7_r2_p2_3_checked_win_sockbuf_len_refuses_above_i32_max() {
    use super::{WINSOCK_ENOBUFS, checked_win_sockbuf_len};
    use crate::error::RtError;

    let max_valid = usize::try_from(i32::MAX).expect("i32::MAX fits in usize");
    assert_eq!(checked_win_sockbuf_len(0, "setsockopt(SO_SNDBUF)"), Ok(0));
    assert_eq!(
      checked_win_sockbuf_len(65_536, "setsockopt(SO_SNDBUF)"),
      Ok(65_536)
    );
    assert_eq!(
      checked_win_sockbuf_len(max_valid, "setsockopt(SO_SNDBUF)"),
      Ok(i32::MAX)
    );

    let one_over = max_valid
      .checked_add(1)
      .expect("i32::MAX + 1 fits in usize");
    assert_eq!(
      checked_win_sockbuf_len(one_over, "setsockopt(SO_SNDBUF)"),
      Err(RtError::DriverRefused {
        call: "setsockopt(SO_SNDBUF)",
        code: Some(WINSOCK_ENOBUFS),
      })
    );
    assert_eq!(
      checked_win_sockbuf_len(usize::MAX, "setsockopt(SO_SNDBUF/SO_RCVBUF)"),
      Err(RtError::DriverRefused {
        call: "setsockopt(SO_SNDBUF/SO_RCVBUF)",
        code: Some(WINSOCK_ENOBUFS),
      })
    );
  }
}
