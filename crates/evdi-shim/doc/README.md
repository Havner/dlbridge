# evdi-shim

The replacement `libevdi.so.1`. The DisplayLink daemon loads it instead of the real libevdi
(through `LD_LIBRARY_PATH`); no `evdi` kernel module is needed.

Environment, read by the shim inside the daemon:

- `DLBRIDGE_SOCKET` - the client socket, default `/run/dlbridge/dlbridge.sock`. Its directory
  must exist (systemd `RuntimeDirectory=dlbridge`).
- `DLBRIDGE_GROUP` - group allowed to connect (socket mode 0660); without it the socket is 0600,
  root only.
- `DLBRIDGE_DEBUG` - set to log every frame event.

The shim logs to stderr, so its lines (prefixed `dlbridge:`) end up in the service's journal.

## Installing by hand

The example assumes the daemon runs as `displaylink-driver.service` and its unit loads the
`evdi` module in `ExecStartPre` (the drop-in clears that); adjust to your unit.

1. `cargo build --release -p evdi-shim`
2. `sudo install -Dm755 target/release/libevdi.so /usr/local/lib64/dlbridge/libevdi.so.1`
3. `sudo install -Dm644 crates/evdi-shim/doc/dlbridge.conf /etc/systemd/system/displaylink-driver.service.d/dlbridge.conf`
4. Edit `DLBRIDGE_GROUP` in it to a group your user is in.
5. `sudo systemctl daemon-reload && sudo systemctl restart displaylink-driver`
6. `cargo run --release -p dlbridge --example pattern` should show a test pattern on every screen
   at 60 fps. Keep `--release`: a debug build paints the pattern slower than the screens run.

To remove it:

1. `sudo rm /etc/systemd/system/displaylink-driver.service.d/dlbridge.conf`
2. `sudo systemctl daemon-reload && sudo systemctl restart displaylink-driver`
