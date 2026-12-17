# dlbridge

Drive screens attached through DisplayLink USB graphics from an application, without adding them
to the desktop.

DisplayLink devices on Linux work through DisplayLink's own userspace daemon, which normally takes
the picture from a virtual DRM card (the `evdi` kernel module) that the compositor draws into. For
small dedicated screens (for example instrument displays in a simulator cockpit) that is the wrong
shape: the screens become extra monitors, every frame goes through the compositor and back, and the
extra outputs can interfere with the main display (for example its variable refresh rate).

dlbridge replaces the daemon's `libevdi.so.1` with its own implementation, which serves frames from
an application over a local socket and shared memory instead. The screens never become monitors,
and the `evdi` kernel module is not used.

Status: early development. The replacement library and the client library work: both screens of
the test setup run at their full 60 fps with no compositor involved. See `crates/evdi-shim/doc/`
for installing the library by hand; packaging comes later.

## Crates

- `dlbridge-proto` - the wire format between the library and its clients.
- `evdi-abi` - the libevdi C ABI (types, callbacks, function signatures), shared by the libraries
  that implement it.
- `evdi-shim` - the replacement `libevdi.so.1` loaded by the DisplayLink daemon.
- `dlbridge` - the client library applications use to push frames, with test examples.
- `kms-bench` - a baseline measurement of the stock path through the `evdi` kernel module.
- `evdi-trace` - a diagnostic `libevdi.so.1` that forwards every call to the real libevdi and logs
  it; built only on request, see `crates/evdi-trace/doc/`.

DisplayLink is a trademark of Synaptics. This project is not affiliated with or endorsed by
Synaptics, and does not include or redistribute any of its software.

## License

MIT OR Apache-2.0
