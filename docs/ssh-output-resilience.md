# SSH output resilience

## Failure mechanism

The previous SSH loop emitted a Tauri event for every SSH data packet. Every
mounted terminal subscribed to that shared event stream. The receiving terminal
called `xterm.write()` without waiting for parsing to complete. Neither the
pre-listener output gate nor the renderer backlog had an application-level byte
limit. A scrollback limit does not bound either of those queues.

Additionally, history recording compressed/encrypted and wrote data while
holding a global map mutex. One slow recorder could delay other sessions and
occupy an asynchronous runtime thread.

## Candidate implementation

* SSH output uses a per-session byte queue capped at 1 MiB. The reader reserves
  room for a maximum packet before reading again. Nothing is discarded from the
  live SSH output stream. The SSH channel receive queue has eight slots, a
  256 KiB receive window and a 32 KiB maximum packet.
* The renderer pulls at most 8 KiB. It schedules another pull only after the
  xterm parsing callback and a timer yield. At most one read and one terminal
  write are in flight per session. UTF-8 bytes and escape sequences are not
  decoded or reconstructed in the transport.
* Input has a bounded, coalescing frontend queue and a 64-command backend queue.
  Ctrl+C bypasses queued frontend input, cancels remaining paste generations,
  and uses a separate backend notification. It can preempt an ordinary input
  write waiting for SSH window credit.
* User disconnect removes the session entry immediately and cancels the entire
  I/O operation through a separate notification. Graceful SSH disconnect is
  attempted with a short deadline. Closing the application does not join
  recording workers or wait for an unbounded output drain.
* A closed session retains only a bounded unread tail, for at most 30 seconds.
  This is a recovery allowance for a slow frontend, not indefinite persistence.
* Recording uses a per-session worker and a bounded queue (32 x 16 KiB data
  chunks). Compression, encryption, disk I/O and finalization do not hold the
  global map mutex or run inside the SSH read loop. If the recorder cannot keep
  up, it stops that recording, marks the metadata truncated and reports the
  condition to the UI. Live terminal data is not dropped because of this.
* Live scrollback is bounded at 10,000 rows (2,000 on low-memory devices), in
  addition to transport limits. This intentionally reduces the previous
  100,000/30,000 row allocation; recordings remain separate.

An overload status lives outside the terminal parser, with Ctrl+C and disconnect
controls. It also exposes a recording failure or rejected input rather than
silently claiming a complete recording or successful send.

## Verification boundaries

The test workflow contains separate checks, not interchangeable evidence:

1. Real production byte-buffer tests and compilation on Windows and Linux.
2. A real Chromium/xterm rendering soak using a bounded synthetic transport.
3. The same production SSH I/O loop against a loopback encrypted SSH server,
   including a full output queue, an independent connection, Ctrl+C and recovery.
4. A native Tauri app under WebKitGTK with real SSH connections and UI actions.

Every stress fixture has a deadline and owned-process cleanup. No production
server, saved credential, real host or existing user profile is used.

The local PTY transport retains its legacy output path in this patch. Do not
claim that the SSH changes also fix arbitrary local-shell output floods.
Native Windows GUI acceptance and slow disk/recording failure injection must be
reported separately from compilation and Linux GUI tests.

Validation is in progress; this document is not a release approval.
