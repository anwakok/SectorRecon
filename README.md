# SectorRecon

Find out what is filling your drive, in seconds. For Windows.

- **Fast:** reads the NTFS Master File Table when run as administrator, and falls back to a parallel folder scan otherwise
- **See it your way:** folder tree, treemap, largest files, file types
- **Search:** find names across the whole scan as you type
- **Developer caches:** finds folders such as `node_modules` that can usually be rebuilt
- **Live and Compare:** keeps sizes up to date, and shows what changed since a saved scan
- **Careful deleting:** asks first, uses the Recycle Bin, and blocks Windows system folders

## Download

Get the installer from the [latest release](https://github.com/anwakok/SectorRecon/releases/latest) and run it. It installs for your user only.

The installer is not signed, so Windows may say it does not know the publisher. Choose *More info*, then *Run anyway*.

## Build

You need [Node.js](https://nodejs.org), [Rust](https://rustup.rs) with the MSVC toolchain, and the Microsoft C++ Build Tools.

```powershell
npm.cmd install
npm.cmd run tauri -- build
```

The installer is written to `src-tauri\target\release\bundle\nsis\`.

## Test

```powershell
cd src-tauri
cargo test
```

## Built with

Rust, [Tauri](https://tauri.app), React and Tailwind CSS.
