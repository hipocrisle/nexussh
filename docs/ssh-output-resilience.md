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

## Implementation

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
4. Native Tauri applications under WebKitGTK (Linux) and WebView2 (Windows),
   with real SSH connections and actual tab, keyboard and window actions.
5. Tests of the production recording methods with a deliberately full or
   disconnected worker queue, including another independent recorder.

Every stress fixture has a deadline and owned-process cleanup. No production
server, saved credential, real host or existing user profile is used.

The local PTY transport retains its legacy output path in this patch. Do not
claim that the SSH changes also fix arbitrary local-shell output floods.
Queue saturation tests do not simulate every filesystem or encryption failure.
An application exit can leave a recording unfinished; this must not stall exit.

## Measured validation

Native Windows and Linux checks both passed in Actions run `47080055754`.
They use a debug Rust app with the compiled production frontend and direct SSH;
the compile-only Xray sidecar placeholder is never executed in these tests.
During a real SSH output flood, another SSH connection echoed input, Ctrl+C
reached the remote fixture, and normal terminal input worked afterwards. Closing
a newly overloaded tab took 78 ms on Windows and 91 ms on Linux. Closing the
application during another fresh flood took 1,515 ms and 729 ms respectively.
Owned test processes were cleaned up on both platforms.

Both-platform application compilation, byte-buffer unit tests and the two
production recording-method saturation/failure tests passed in `47080442817`.
The recorder tests verify one failure notification, a healthy independent
recorder and nonblocking finalization with a full queue.

Eight one-second samples of the app and its WebView process tree stayed between
535 and 559 MiB RSS on Windows, and 368 and 376 MiB PSS on Linux. CPU time grew by
3.47 core-seconds over 8.19 wall-seconds on Windows and 4.31 over 8.24 on Linux.
These are short native measurements, not a long-duration memory-leak proof;
Windows RSS and Linux PSS are different accounting measures.

A separate 120-second Chromium/xterm soak processed 80,961,536 bytes, including
small lines, long lines, ANSI and unfinished OSC sequences. It kept the source
queue at or below 1 MiB and allowed only one terminal write in flight. Maximum
timer delay was 35.2 ms and reported JavaScript heap peaked at 23.1 MB. This test
uses the production rendering pump with a bounded source fixture; it is not an
end-to-end native SSH throughput benchmark. Bytewise UTF-8/ANSI reconstruction
and bounded input coalescing were also checked.

The encrypted loopback SSH test imports the actual production I/O loop. It
checks a full output buffer, a second connection, Ctrl+C, recovery and
cancellation. Each fixture has a fixed deadline and cleanup. This patch is
prepared on a separate branch; these results do not publish an application
update or approve an unrelated release.

## Release

Scheduled for `3.2.0-beta.2`: bounded SSH output, independent controls and
per-session recording workers. This does not resolve the separate Cisco
connection diagnostic or change the local PTY output path.
