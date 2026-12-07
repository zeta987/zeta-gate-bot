include!(concat!(env!("OUT_DIR"), "/t2s.rs"));

pub(super) fn t2s(c: char) -> char {
    match T2S.binary_search_by_key(&c, |&(original, _)| original) {
        Ok(index) => T2S[index].1,
        Err(_) => c,
    }
}
