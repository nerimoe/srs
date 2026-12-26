# Senbei, as srs has it

The unpacker of [Senbei](https://github.com/Momoko-Ayase/Senbei), a static unpacker for programs
packed with CrackProof: its crates `senbei-engine`, `senbei-crypto`, `senbei-pe`, `senbei-elf`
and `senbei-i18n`, as they are at commit `e2a7a58769520924eeeaad9dd9380f5647977a9f` (version
1.4.1). Its command line tool, its desktop app and the rest are not here. Senbei is under the
GNU Affero General Public License, version 3 only: see `LICENSE`.

srs unpacks a packed program of a game with it when it starts the game, and runs what it
unpacks to: see `crates/plugins/src/unpack.rs`.

## What is changed

The files are those of Senbei, but for one addition, in `senbei-engine/src/windows`:

- `unpack_auto_relocatable` (`mod.rs`) unpacks as `unpack_auto` does, and leaves an EXE with its
  table of base relocations and its `DllCharacteristics`. Senbei takes both away from an EXE, so
  that Windows loads the unpacked file where it asks to be. srs puts the program into a process
  that Windows has made of the packed file, at an address of Windows' choosing, and has to move
  it there by that table.
- The two places that take them away (`exe/pipeline.rs` and `exe/pipeline/pe32.rs`) leave them
  while `unpack_auto_relocatable` runs.

`Cargo.toml` and `rustfmt.toml` here are of srs: the crates are a workspace of their own, which
that of srs leaves out, with what Senbei's workspace says of them.

To take a later Senbei: copy the five folders and `LICENSE` over these, and make that change
again.
