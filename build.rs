//! Generate the Traditional-to-Simplified table from the OpenCC dictionary.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

fn main() -> std::io::Result<()> {
    const DICTIONARY: &str = "data/TSCharacters.txt";
    println!("cargo:rerun-if-changed={DICTIONARY}");

    let data = fs::read_to_string(DICTIONARY)?;
    let mappings: BTreeMap<_, _> = data
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let (original, candidates) = line.split_once('\t')?;
            let simplified = candidates.split_whitespace().next()?;
            Some((single_char(original)?, single_char(simplified)?))
        })
        .collect();

    let target = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR")).join("t2s.rs");
    let mut output = BufWriter::new(fs::File::create(target)?);
    writeln!(output, "static T2S: &[(char, char)] = &[")?;
    for (original, simplified) in mappings {
        writeln!(output, "    ({original:?}, {simplified:?}),")?;
    }
    writeln!(output, "];")?;
    output.flush()
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let first = chars.next()?;
    chars.next().is_none().then_some(first)
}
