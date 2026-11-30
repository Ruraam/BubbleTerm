# BubbleTerm

A modern, production-oriented terminal emulator for Linux Wayland, written in Rust.

BubbleTerm is designed to run on mainstream Wayland compositors independently of BubbleOS and BubbleWM. X11 is intentionally out of scope.

## Project status

**Early development — foundation phase.** APIs, crate boundaries, and implementation details may evolve as the project is validated.

## Goals

- Native Wayland client; no X11 backend.
- Robust terminal emulation with a well-tested VT implementation.
- GPU-accelerated rendering with a controlled software fallback.
- Responsive custom interface with the **Bubble Glass** visual identity.
- Strong process lifecycle, input, clipboard, and parser security.
- Reproducible builds, strict CI, and Debian packaging.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md), [ARCHITECTURE.md](docs/ARCHITECTURE.md), and [ROADMAP.md](docs/ROADMAP.md).

## License

License selection is pending. Do not assume this project is licensed for redistribution until a license file is added.

## Related projects

- [URAAM](https://github.com/Ruraam/Uraam) — Android ADB application management and debloating toolkit.
- [Debup](https://github.com/Ruraam/debup) — Hybrid APT and GitHub Releases package manager for Debian-based systems.
- [Omnish](https://github.com/Ruraam/Omnish) — Lightweight terminal file manager and system console.
- [ULPM](https://github.com/Ruraam/ulpm) — Rootless, sandboxed Linux application runtime and LPK package format.
- [BubbleOS](https://github.com/Ruraam/Bubbleos) — Experimental immutable, atomic Linux operating system.
- [BubbleWM](https://github.com/Ruraam/BubbleWM) — Native, lightweight Wayland compositor written in Rust.

**Project showcase:** [Ruraam Technologies](https://ruraam.github.io/?v=2) — discover the other projects in the ecosystem.
