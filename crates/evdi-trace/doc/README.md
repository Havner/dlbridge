# evdi-trace

A logging pass-through `libevdi.so.1`. Loaded by a libevdi consumer (the DisplayLink daemon) in
place of the real library, it forwards every call to the real libevdi and logs the arguments,
results and time spent, including the events delivered to the caller's callbacks.

Environment:

- `EVDI_TRACE_REAL` - path of the real library, default `/usr/lib64/libevdi.so.1`.
- `EVDI_TRACE_LOG` - file the log is appended to, default stderr.

Not built by a plain `cargo build`; build it explicitly.

## Tracing the daemon

The example assumes the daemon runs as `displaylink-driver.service`; adjust the unit name.

1. `cargo build --release -p evdi-trace`
2. `sudo install -Dm755 target/release/libevdi_trace.so /usr/local/lib64/evdi-trace/libevdi.so.1`
3. `sudo install -Dm644 crates/evdi-trace/doc/trace.conf /etc/systemd/system/displaylink-driver.service.d/trace.conf`
4. `sudo systemctl daemon-reload && sudo systemctl restart displaylink-driver`
5. Read `/var/log/evdi-trace.log`. Frame calls only appear while something sets a mode and
   draws (a compositor, or `kms-bench` with the cards hidden from the compositor).

To remove it:

1. `sudo rm /etc/systemd/system/displaylink-driver.service.d/trace.conf`
2. `sudo systemctl daemon-reload && sudo systemctl restart displaylink-driver`
