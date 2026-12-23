// The radio while the phone may sleep: the watcher (bluez/watcher.rs), the
// link (bluez/link.rs), the radio's connect and disconnect
// (bluez/radio.rs), the presence controller's connect, retry and
// keep-awake decisions (protocol_client.rs `controller`, phone_key.rs
// `Proximity` and `RetryAwake`) and the lease rule (core.rs
// `cpu_lease_wanted`), with BlueZ, the car and the phone's suspend as the
// environment. See docs/verification.md.
//
// The configuration is the one where sleeping matters: "Let the phone
// sleep" on, bluetoothd with `ConnectDevice` (-E), the car's address known.
// The lease is then wanted only while `RetryAwake` wants it.
//
// The phone and time. A suspended phone runs no timers: the watcher's
// retry wait and hold refresh, the controller's tick, the proximity
// deadlines and the `RetryAwake` cap all measure awake time (`Instant` is
// CLOCK_MONOTONIC, which stops in suspend), and so does the kernel's 40 s
// limit on a pending connection. Bluetooth events wake it: a connection
// that completes or fails, a link that drops, an advertisement while
// discovery runs. Time is reduced to "a deadline is due or not"; every
// timer-driven step needs the phone awake.
//
// Assumed, not modelled: the work an event starts (queued commands and
// observations, an operation in progress) ends before the phone can
// suspend again (`canSleep`); the field logs show events handled promptly,
// timers not. The watcher's own reaction to the event that woke the phone
// is part of the waking step.
module radio {
  type State = {
    // ---- environment
    carNear: bool,        // the car is in radio range
    acl: bool,            // BlueZ reports the car's device Connected
    asleep: bool,         // the phone is suspended
    // ---- watcher (bluez/watcher.rs `Task`)
    paused: bool,
    resumeQueued: bool,   // a `Command::Resume` in its queue (`Resumer`)
    // `Pending`: "none", "calling" (ConnectDevice pending), "waiting"
    // (after a fast failure), "held" (link up, reported, not taken).
    pending: str,
    fast: int,            // fast failures in a row
    passiveFailed: bool,  // back to discovery
    // A ConnectDevice abandoned by `Pause`: bluetoothd still runs it
    // ("attempt left to bluetoothd").
    leftToBluez: bool,
    // ---- the radio's link (bluez/radio.rs `State::link`)
    // "none", "up" (its task runs), "ended" (task done, not reaped yet).
    link: str,
    // The Go library asked to close it (`closed`): "none", "released",
    // or "unusable" (its stream can no longer be trusted). Kept until the
    // next link.
    goClose: str,
    // How the last link ended ("none" while up or never) and how many
    // `Disconnected` observations it reported.
    endReason: str,
    linkReports: int,
    // ---- presence controller (protocol_client.rs `controller`)
    op: str,              // the radio operation it runs: "none", "linking", "handshake"
    keyConnected: bool,   // `inner.connected`
    // A status poll is due: right after the key connects, then every 15 s.
    pollDue: bool,
    near: bool,           // `Proximity::near`
    targetFresh: bool,    // a target that `can_connect` accepts
    // The target is a link the watcher reported (`Target::linked`), not an
    // advertisement heard while discovering.
    targetLinked: bool,
    retryDue: bool,       // `Proximity::retry_at` passed or unset
    // `RetryAwake`: "off" (no episode), "on" (within the cap), "spent".
    episode: str,
    // Observations not yet read by the controller.
    seen: bool,           // an `Advertisement` (the watcher published the car)
    seenLinked: bool,     // ... of a link
    lossQueued: bool,     // a `Disconnected`
    // ---- history, for the properties and the replay
    reusedClosed: bool,   // an operation went on over a link Go had closed
    lossReports: int,     // `Disconnected` observations of all links so far
  }

  // `Pacing::max_fast_address` (20 in the app): any bound shows the same.
  pure val MaxFast = 2

  var st: State

  // ---------------------------------------------------------------- views

  // core.rs `cpu_lease_wanted` with phone_may_sleep and ConnectDevice.
  // An episode runs on through short connections, which need no lease.
  pure def leaseWanted(s: State): bool = s.episode == "on" and not(s.keyConnected)

  // Work an event started that runs before the phone can suspend again,
  // including a connection the controller can start now: it does in the
  // same pass that read the report.
  pure def busy(s: State): bool = or {
    s.op != "none", s.resumeQueued, s.seen, s.lossQueued,
    s.link == "up" and (not(s.acl) or s.goClose != "none"),
    canConnect(s),
    s.keyConnected and s.pollDue,
  }

  pure def canSleep(s: State): bool = not(s.asleep) and not(leaseWanted(s)) and not(busy(s))

  // A connection request bluetoothd keeps for the car: its completion
  // wakes the phone when the car comes.
  pure def requestPending(s: State): bool =
    not(s.acl) and (s.pending == "calling" or s.leftToBluez)

  pure def discovering(s: State): bool = s.passiveFailed and not(s.paused)

  // `Link::is_up`
  pure def linkUsable(s: State): bool = s.link == "up" and s.goClose == "none"

  // `Proximity::can_connect`, for a key not connected.
  pure def canConnect(s: State): bool =
    not(s.keyConnected) and s.near and s.targetFresh and s.retryDue

  // ------------------------------------------------------- watcher pieces

  // `Task::attempt`: hold a link that is up already, else ask for one.
  pure def attempt(s: State): State =
    if (s.acl) { ...s, pending: "held", seen: true, seenLinked: true }
    else { ...s, pending: "calling" }

  // `Task::seek` after an event: keep a request pending, or discover.
  pure def seek(s: State): State =
    if (s.paused or s.passiveFailed) s
    else if (s.pending == "none") attempt({ ...s, fast: 0 })
    else s

  // `Command::Pause`: `abandon_pending` keeps a link that came up, and
  // leaves a ConnectDevice to bluetoothd.
  pure def pause(s: State): State = {
    val left = s.pending == "calling" and not(s.acl)
    { ...s, paused: true, pending: "none", leftToBluez: s.leftToBluez or left }
  }

  // ---------------------------------------------------------- link pieces

  // The link task ends (`link::Task::end`): `Disconnected` unless we or Go
  // released it, the disconnect unless the car dropped it, and the
  // watcher's `Resumer` at the end of its thread.
  pure def linkEnds(s: State, reason: str): State = {
    val reported = reason != "released"
    {
      ...s,
      link: "ended",
      endReason: reason,
      linkReports: if (reported) s.linkReports + 1 else s.linkReports,
      lossReports: if (reported) s.lossReports + 1 else s.lossReports,
      lossQueued: s.lossQueued or reported,
      acl: if (reason == "dropped") s.acl else false,
      resumeQueued: true,
    }
  }

  // `State::end_link`: `Link::close` waits for the task. A task still
  // running reads Go's close request before the close: an unusable link
  // is reported as such.
  pure def endLink(s: State): State =
    if (s.link == "none") s
    else {
      val ended =
        if (s.link == "up") linkEnds(s, if (s.goClose == "unusable") "unusable" else "released")
        else s
      { ...ended, link: "none" }
    }

  // `State::reap_link`: finish a link that ended by itself or that Go closed.
  pure def reapLink(s: State): State =
    if (s.link != "none" and not(linkUsable(s))) endLink(s) else s

  // The Go library gives up on the link during an operation: the close
  // request comes before the operation's result (docs/tesla-ble-abi.md).
  pure def goCloses(s: State, reason: str): State =
    if (s.link == "up" and s.goClose == "none") { ...s, goClose: reason } else s

  // A new link for this operation (`open_link` after `connect::connect`).
  // `watcher.connected()` ends the fallback to discovery.
  pure def newLink(s: State): State =
    { ...s, acl: true, link: "up", goClose: "none", endReason: "none", linkReports: 0,
      passiveFailed: false }

  // ----------------------------------------------------- presence pieces

  // `RetryAwake::wanted` in the controller's loop. A connection leaves the
  // episode as it is: only one that lasts ends it (`connectionLasts`).
  pure def retryAwake(s: State): State =
    if (not(s.near)) { ...s, episode: "off" }
    else if (s.keyConnected) s
    else if (s.episode == "off") { ...s, episode: "on" }
    else s

  // `Proximity::link_dropped` (NotConnected) or `Proximity::failed`.
  pure def connectFailed(s: State, dropped: bool): State =
    if (dropped) { ...s, op: "none", targetFresh: false, retryDue: false }
    else { ...s, op: "none", retryDue: false }

  // ------------------------------------------------- environment actions

  action carComes = all { not(st.carNear), st' = { ...st, carNear: true } }

  action carGoes = all { st.carNear, st' = { ...st, carNear: false } }

  // A connection completes: the watcher's ConnectDevice, or one left to
  // bluetoothd. It wakes the phone. A watcher that is not paused reports
  // it (`called`, or the `Connected` signal).
  action aclUp = all {
    st.carNear,
    not(st.acl),
    st.pending == "calling" or st.leftToBluez,
    val s = { ...st, acl: true, asleep: false, leftToBluez: false }
    st' = if (s.paused) s
      else if (s.pending == "calling") { ...s, pending: "held", fast: 0, seen: true, seenLinked: true }
      else { ...s, seen: true, seenLinked: true },
  }

  // The link drops, at any time (the edge of range does it again and
  // again). It wakes the phone. A held link sends the watcher back to a
  // request (`check_held`); the link's own task sees it in its own step.
  action aclDrop = all {
    st.acl,
    val s = { ...st, acl: false, asleep: false }
    st' = if (s.pending == "held") attempt({ ...s, fast: 0 }) else s,
  }

  // A pending request fails at once (bluetoothd still busy, the
  // controller refusing). Its reply wakes the phone.
  action callFailsFast = all {
    st.pending == "calling",
    not(st.acl),
    val s = { ...st, asleep: false, fast: st.fast + 1 }
    st' = if (s.fast >= MaxFast) { ...s, pending: "none", passiveFailed: true }
      else { ...s, pending: "waiting" },
  }

  // The kernel gives up after 40 s of awake time: issued again at once.
  action callTimesOut = all {
    not(st.asleep),
    st.pending == "calling",
    not(st.acl),
    st' = { ...st, fast: 0 },
  }

  // While discovery runs, the car's advertisements wake the phone and are
  // published.
  action advertisement = all {
    discovering(st),
    st.carNear,
    st' = { ...st, asleep: false, seen: true, seenLinked: false },
  }

  // The phone suspends once nothing holds it awake.
  action suspend = all { canSleep(st), st' = { ...st, asleep: true } }

  // ------------------------------------------------------ watcher actions

  action watcherResumes = all {
    not(st.asleep),
    st.resumeQueued,
    st' = seek({ ...st, resumeQueued: false, paused: false }),
  }

  // The wait after a fast failure is over.
  action watcherRetries = all {
    not(st.asleep),
    st.pending == "waiting",
    st' = attempt(st),
  }

  // A held link is reported again (`hold_refresh`): targets expire.
  action watcherRefreshes = all {
    not(st.asleep),
    st.pending == "held",
    st.acl,
    st' = { ...st, seen: true, seenLinked: true },
  }

  // --------------------------------------------------------- link actions

  // The link's task sees the car's device disconnect (or its check finds
  // it down).
  action linkSeesDrop = all {
    st.link == "up",
    not(st.acl),
    st' = linkEnds(st, "dropped"),
  }

  // The link's task reads Go's close request.
  action linkSeesClose = all {
    not(st.asleep),
    st.link == "up",
    st.goClose != "none",
    st.op == "none",
    st' = linkEnds(st, st.goClose),
  }

  // ----------------------------------------------------- presence actions

  // One pass of the controller's loop: read observations, then
  // `RetryAwake`. Every controller step that ends an operation updates
  // `RetryAwake` too: the loop does at the end of each pass. A lost link
  // takes the target with it (`Proximity::link_lost`); it is reported
  // before the watcher can report the next one.
  action presenceTick = all {
    not(st.asleep),
    st.op == "none",
    val s1 = if (st.lossQueued) { ...st, lossQueued: false, keyConnected: false, targetFresh: false }
      else st
    val s2 = if (s1.seen) { ...s1, seen: false, near: true, targetFresh: true, targetLinked: s1.seenLinked }
      else s1
    st' = retryAwake(s2),
  }

  // `ConnectTarget`: reuse a usable link, else pause the watcher and open
  // one (`State::connect`). A link the watcher reported that is gone fails
  // the connection before the watcher is paused, so its request goes on.
  // `connectFailed`: a gone link is `NotConnected`.
  action connectStarts = all {
    not(st.asleep),
    st.op == "none",
    not(st.seen),
    not(st.lossQueued),
    canConnect(st),
    val s = reapLink(st)
    st' = if (linkUsable(s)) { ...s, op: "handshake", reusedClosed: s.reusedClosed or s.goClose != "none" }
      else if (s.targetLinked and not(s.acl)) retryAwake(connectFailed(s, true))
      else { ...pause(s), op: "linking" },
  }

  // `connect::connect`: adopt the reported link, or (a discovery target)
  // connect while the car is in range: `Device1.Connect` is retried until
  // the deadline, which ends as `TimedOut`. Otherwise the target is lost
  // and the watcher resumes.
  action linkOpens = all {
    not(st.asleep),
    st.op == "linking",
    val adopt = st.targetLinked
    val up = if (adopt) st.acl else st.carNear
    st' = if (up) { ...newLink(st), op: "handshake", leftToBluez: false }
      else retryAwake(connectFailed({ ...st, resumeQueued: true }, adopt)),
  }

  // The Go library's handshake over the link. It may fail at any point:
  // then Go has closed the link, or the link ended under it, and the radio
  // reaps it (`State::connect` after `forward`).
  action handshakeEnds = all {
    not(st.asleep),
    st.op == "handshake",
    nondet ok = Bool.oneOf()
    nondet reason = Set("released", "unusable").oneOf()
    nondet dropped = Bool.oneOf()
    val usable = linkUsable(st) and st.acl
    if (ok and usable)
      st' = retryAwake({ ...st, op: "none", keyConnected: true, retryDue: true, pollDue: true })
    else
      st' = retryAwake(connectFailed(reapLink(goCloses(st, reason)), dropped))
  }

  // A status poll while connected (`BodyControllerState`), when due. It may fail:
  // Go may close the link as unusable, and a failure in
  // [Uncertain, Cancelled, TimedOut, NotConnected] marks the key not
  // connected.
  action statusPolls = all {
    not(st.asleep),
    st.op == "none",
    st.keyConnected,
    not(st.lossQueued),
    st.pollDue,
    nondet outcome = Set("ok", "closed", "failed").oneOf()
    val s = reapLink(if (outcome == "closed") goCloses({ ...st, pollDue: false }, "unusable")
      else { ...st, pollDue: false })
    st' = retryAwake(if (outcome == "ok") s else { ...s, keyConnected: false }),
  }

  // A held link is reported again every second, long before the 4 s and
  // 15 s deadlines below.
  pure def refreshed(s: State): bool = s.pending == "held" and s.acl

  // Deadlines measured in awake time.
  action targetExpires = all {
    not(st.asleep),
    st.targetFresh,
    not(refreshed(st)),
    st' = { ...st, targetFresh: false },
  }

  action retryElapses = all { not(st.asleep), not(st.retryDue), st' = { ...st, retryDue: true } }

  action capElapses = all { not(st.asleep), st.episode == "on", st' = { ...st, episode: "spent" } }

  // The key stayed connected 30 s (`RETRY_AWAKE_SETTLED`): the approach is
  // over, and the next drop starts a new one with a full cap.
  action connectionLasts = all {
    not(st.asleep),
    st.keyConnected,
    st.episode != "off",
    st' = { ...st, episode: "off" },
  }

  // 15 s since the last status poll.
  action pollElapses = all {
    not(st.asleep),
    st.keyConnected,
    not(st.pollDue),
    st' = { ...st, pollDue: true },
  }

  // 15 s without the car while not connected: far, and `Disconnect`
  // releases whatever link is left (`Proximity::tick`).
  action departs = all {
    not(st.asleep),
    st.op == "none",
    st.near,
    not(st.keyConnected),
    not(st.seen),
    not(refreshed(st)),
    val s = endLink(st)
    st' = retryAwake({ ...s, near: false, targetFresh: false, retryDue: true }),
  }

  // ---------------------------------------------------------------- spec

  // Presence just started: the watcher keeps a request pending for a car
  // that is away.
  action init = st' = {
    carNear: false, acl: false, asleep: false,
    paused: false, resumeQueued: false, pending: "calling", fast: 0, passiveFailed: false,
    leftToBluez: false,
    link: "none", goClose: "none", endReason: "none", linkReports: 0,
    op: "none", keyConnected: false, pollDue: false, near: false, targetFresh: false,
    targetLinked: false, retryDue: true, episode: "off", seen: false, seenLinked: false,
    lossQueued: false,
    reusedClosed: false, lossReports: 0,
  }

  action step = any {
    carComes, carGoes, aclUp, aclDrop, callFailsFast, callTimesOut, advertisement, suspend,
    watcherResumes, watcherRetries, watcherRefreshes,
    linkSeesDrop, linkSeesClose,
    presenceTick, connectStarts, linkOpens, handshakeEnds, statusPolls,
    targetExpires, retryElapses, capElapses, connectionLasts, pollElapses, departs,
  }

  // ---------------------------------------------------------------- replay

  // `bluez/replay_tests.rs` replays runs of `replayStep` against the code:
  // presence over the radio and the fake bluetoothd, with time frozen. The
  // code reacts to an event on its own threads, promptly but not at a
  // moment a test can pick, so here those reactions (`promptStep`) all come
  // before the next event or deadline (`externalStep`): the replay does the
  // latter and compares once the former are done. The exhaustive checks use
  // `step`, where the two interleave freely.

  // The controller's pass changes something: observations to read, or
  // `RetryAwake` to update.
  pure def tickChanges(s: State): bool = s.seen or s.lossQueued or retryAwake(s) != s

  // Some reaction is still to come: exactly when `promptStep` is enabled.
  pure def promptPending(s: State): bool = and {
    not(s.asleep),
    or {
      s.resumeQueued,
      s.link == "up" and not(s.acl),
      s.link == "up" and s.goClose != "none" and s.op == "none",
      s.op == "none" and tickChanges(s),
      s.op == "none" and not(s.seen) and not(s.lossQueued) and canConnect(s),
      s.op != "none",
      s.op == "none" and s.keyConnected and not(s.lossQueued) and s.pollDue,
    },
  }

  action promptStep = any {
    watcherResumes, linkSeesDrop, linkSeesClose,
    all { tickChanges(st), presenceTick },
    connectStarts, linkOpens, handshakeEnds, statusPolls,
  }

  action externalStep = any {
    carComes, carGoes, aclUp, aclDrop, callFailsFast, callTimesOut, advertisement, suspend,
    watcherRetries, watcherRefreshes,
    targetExpires, retryElapses, capElapses, connectionLasts, pollElapses, departs,
  }

  action replayStep = if (promptPending(st)) promptStep else externalStep

  // ----------------------------------------------------------- properties

  // The watcher never stays paused once there is no link: when no
  // operation runs and no link is up, it is looking for the car or about
  // to (a `Resume` is queued).
  val watcherFollowsLink =
    (st.op == "none" and st.link != "up" and not(st.resumeQueued)) implies not(st.paused)

  // An operation never goes on over a link the Go library has closed.
  val noClosedLinkReused = not(st.reusedClosed)

  // A link Go closed ends the way Go said, unless the car dropped it
  // first: an unusable link is not released silently.
  val goCloseHonoured =
    (st.link != "up" and st.goClose != "none" and Set("released", "unusable").contains(st.endReason))
      implies st.endReason == st.goClose

  // A lost link is reported exactly once, a released one never.
  val lossReportedOnce = and {
    st.linkReports <= 1,
    (st.link != "up" and Set("dropped", "unusable").contains(st.endReason))
      implies st.linkReports == 1,
    st.endReason == "released" implies st.linkReports == 0,
  }

  // The phone key never believes it is connected without a link, once the
  // observations are read.
  val keyNeedsLink =
    (st.keyConnected and st.op == "none" and not(st.lossQueued)) implies st.link == "up"

  // While the phone sleeps, something will wake it when it has to act: a
  // request for the car is pending, discovery runs, or the key is
  // connected. Not part of `safety`: with the 60 s `RetryAwake` cap it does
  // not hold (docs/verification.md).
  val sleepHasWaker =
    st.asleep implies (requestPending(st) or discovering(st) or st.keyConnected)

  val safety = and {
    watcherFollowsLink, noClosedLinkReused, goCloseHonoured, lossReportedOnce, keyNeedsLink,
  }
}
