//! Programs of a game that are packed with CrackProof, as what they unpack to.
//!
//! A game comes with its programs packed: a small loader in place of the program, which unpacks
//! the rest when the program starts, after it has looked for debuggers and for drivers of the
//! cabinet. What is in the file is enough to unpack it, which Senbei does (`third_party/senbei`),
//! and srs unpacks such a program itself when it starts it: `launch` puts what it unpacks to
//! into the new process before the process runs, so that none of the loader ever does, and the
//! file of the game stays as it is. A program that is not packed is itself.
//!
//! Whoever looks at the code of a program of the game, such as `patch`, looks at it through
//! [`program`], and finds the same as the game does.

/// The program of `file` as it runs: what it unpacks to if it is packed, a whole program as a
/// file of it would be, and `file` itself if it is not. With whether it was packed.
///
/// An EXE that was packed has its table of base relocations, which says what to change when
/// the program is elsewhere than it asks to be.
pub fn program(file: Vec<u8>) -> Result<(Vec<u8>, bool), String> {
    if senbei_engine::windows::detect(&file).is_none() {
        return Ok((file, false));
    }
    let unpacked = senbei_engine::windows::unpack_auto_relocatable(&file);
    unpacked.map(|(_, image)| (image, true)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_is_not_packed_is_itself() {
        let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let (program, packed) = program(own.clone()).unwrap();
        assert!(!packed && program == own);
        // Nor is what is no program at all.
        assert_eq!(super::program(b"MZ".to_vec()), Ok((b"MZ".to_vec(), false)));
        assert_eq!(super::program(Vec::new()), Ok((Vec::new(), false)));
    }
}
