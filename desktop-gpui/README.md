# OpenCode2API Desktop (GPUI)

Native desktop shell for OpenCode2API built with
[GPUI Kit](https://github.com/longbridge/gpui-kit).

## Build

Linux (Debian/Ubuntu) system dependencies:

```bash
sudo apt-get install -y cmake ninja-build pkg-config clang libclang-dev nasm \
  libfontconfig1-dev libfreetype-dev libwayland-dev libxkbcommon-dev \
  libxkbcommon-x11-dev libx11-dev libxcb1-dev libxext-dev \
  libvulkan-dev libegl1-mesa-dev
```

Then:

```bash
cargo run
```

The login screen connects to the gateway WebUI/admin listener
(default `http://127.0.0.1:18081`).

The crate is independent from the gateway package, so it has its own
`Cargo.lock` and does not affect the server build.
