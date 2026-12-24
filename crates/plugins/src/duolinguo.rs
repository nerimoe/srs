//! Built-in `duolinguo`: finds duolinguo, a mod for CHUNITHM that segatools users inject with the
//! game, in the plugins folder, and has `launch` load it into the game. It is not loaded into srs,
//! and is used only with that game (`game.chusan`).
//!
//! It is known by its name, which its builds have in them, whatever the file is called, and by
//! having no exports, as it does all it does when it is loaded.

use srs_plugin::Registrar;

/// What every build of it has in it, in any case of letters: in what it says, and where it was
/// built.
const MARKER: &[u8] = b"duolinguo";

fn is_duolinguo(path: &std::path::Path, exports: &[String]) -> bool {
    let is_dll = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"));
    is_dll
        && exports.is_empty()
        && std::fs::read(path)
            .is_ok_and(|bytes| bytes.windows(MARKER.len()).any(|w| w.eq_ignore_ascii_case(MARKER)))
}

pub fn register(reg: &mut Registrar<'_>) {
    reg.name("duolinguo").category(&srs_sega::category::SRS);
    reg.on_init(|ctx| {
        ctx.add_loader(|file, reg| {
            if !is_duolinguo(file.path(), &file.exports()) {
                return false;
            }
            // It is a mod for CHUNITHM NEW: with any other game it stays out, as the plugin of that
            // game is not there.
            reg.name(format!("duolinguo.{}", file.stem())).uses("launch").uses("chusan");
            let path = file.path().to_string_lossy().into_owned();
            reg.on_init(move |ctx| {
                let state = ctx.service("launch")?.state("game_dlls")?;
                state.set(path.as_bytes());
                ctx.on_stop(move || drop(state));
                ctx.log(format!("{path} goes into the game"));
                Ok(())
            });
            true
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_by_what_it_says_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("srs_duolinguo_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mod_dll, other) = (dir.join("anything.dll"), dir.join("other.dll"));
        std::fs::write(&mod_dll, b"MZ...\\repos\\Duolinguo\\Release\\x.pdb...").unwrap();
        std::fs::write(&other, b"MZ nothing to see").unwrap();
        assert!(is_duolinguo(&mod_dll, &[]));
        assert!(!is_duolinguo(&mod_dll, &["chuni_io_jvs_poll".into()]));
        assert!(!is_duolinguo(&other, &[]));
        assert!(!is_duolinguo(&dir.join("anything.txt"), &[]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
