# mondomix-mp3

The MP3 encoder of [MondoMix](https://mondomix.app), a DJ mix editor. It is a
small command-line program that turns a WAV file into an MP3 file with the
[LAME](https://lame.sourceforge.io/) encoder (LAME 4.0, built from source by
the Rust crate [mp3lame-sys](https://github.com/DoumanAsh/mp3lame-sys)
0.2.0).

MondoMix ships this program next to the app and starts it as a separate
process. LAME is linked into this program only, never into MondoMix itself.
This repository holds the complete source of the program as shipped in
MondoMix 0.1.11, so you can read it, change it and build your own.

## Build

You need [Rust](https://rustup.rs/) and a C compiler (Visual Studio Build
Tools on Windows, Xcode Command Line Tools on macOS).

```
cargo build --release --locked --offline
```

The program is then `target/release/mondomix-mp3` (`.exe` on Windows).
All dependencies, including the LAME sources, are in `vendor/`, so the
build needs no network.

## Use your own build in MondoMix

Replace the file that came with MondoMix by your build, keeping the name:

- Windows: `mondomix-mp3.exe` in the MondoMix installation folder
  (usually `%LOCALAPPDATA%\MondoMix`)
- macOS: `MondoMix.app/Contents/MacOS/mondomix-mp3`

MondoMix talks to the program over its command line:

```
mondomix-mp3 [-b 320 --cbr | -V 0] [-q 0] [--tt TITLE] [--tc COMMENT] IN.wav OUT.mp3
mondomix-mp3 --version
```

Progress goes to stderr as `  done/total  (NN%)|`, separated by `\r`.

## Licence

- This program and mp3lame-sys: GNU Lesser General Public License, version 3
  or later (`LICENSE`). The LGPL adds permissions to the GNU General Public
  License, version 3 (`COPYING.GPL-3`).
- LAME: GNU Library General Public License, version 2 or later
  (`COPYING.LAME`).

MondoMix itself is not open source and is not covered by these licences.
