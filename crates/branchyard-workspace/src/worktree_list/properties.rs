//! What must hold of the parser for every input; the tests below run it on
//! seeded bytes and the fuzz target `worktrees` on the ones a fuzzer picks.

use super::{parse, path, WorktreeEntry};

const FRAGMENTS: &[&[u8]] = &[
    b"\0",
    b"\0\0",
    b"worktree /r",
    b"worktree ",
    b"worktree",
    b"branch refs/heads/main",
    b"branch ",
    b"bare",
    b"prunable gitdir file points to non-existent location",
    b"locked worktree x\ny",
    b"detached",
    b"HEAD 0123456789012345678901234567890123456789",
    b" ",
    b"\xe9",
    b"\n",
];

/// The attributes of each entry of `out`: records end with an empty
/// attribute, or where the next `worktree` begins.
fn naive_records(out: &[u8]) -> Vec<Vec<&[u8]>> {
    let mut records: Vec<Vec<&[u8]>> = vec![Vec::new()];
    for attribute in out.split(|b| *b == 0) {
        if attribute.is_empty() || attribute == b"worktree" || attribute.starts_with(b"worktree ") {
            records.push(Vec::new());
        }
        if let (false, Some(record)) = (attribute.is_empty(), records.last_mut()) {
            record.push(attribute);
        }
    }
    records.retain(|record| !record.is_empty());
    records
}

fn value<'a>(record: &[&'a [u8]], name: &str) -> Option<&'a [u8]> {
    let named = format!("{name} ");
    record
        .iter()
        .rev()
        .find_map(|attribute| match *attribute == name.as_bytes() {
            true => Some(&b""[..]),
            false => attribute.strip_prefix(named.as_bytes()),
        })
}

/// The list is its records, each with its own path and flags: no entry is
/// dropped, joined with the next or given another's attributes, and a list
/// that does not say which worktree an attribute is of is refused.
pub(crate) fn a_list_is_its_records(data: &[u8]) -> Result<(), String> {
    let out = match data.split_first() {
        Some((0, rest)) => rest.to_vec(),
        Some((_, rest)) => rest
            .iter()
            .flat_map(|b| FRAGMENTS[usize::from(*b) % FRAGMENTS.len()])
            .copied()
            .collect(),
        None => Vec::new(),
    };
    let records = naive_records(&out);
    let valid = records
        .iter()
        .all(|record| record[0].len() > "worktree ".len() && record[0].starts_with(b"worktree "));
    let shown = out.escape_ascii();
    let entries = match (parse(&out), valid) {
        (Ok(entries), true) => entries,
        (Err(_), false) => return Ok(()),
        (got, _) => return Err(format!("{shown}: valid is {valid}, read as {got:?}")),
    };
    if entries.len() != records.len() {
        return Err(format!("{shown}: {} entries", entries.len()));
    }
    for (entry, record) in entries.iter().zip(&records) {
        let expected = WorktreeEntry {
            path: path(&record[0]["worktree ".len()..])?,
            branch: value(record, "branch").and_then(|b| Some(std::str::from_utf8(b).ok()?.into())),
            bare: value(record, "bare").is_some(),
            prunable: value(record, "prunable").is_some(),
        };
        if *entry != expected {
            return Err(format!("{shown}: {entry:?}, not {expected:?}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::a_list_is_its_records;
    use branchyard_support::rng::SplitMix64;

    #[test]
    fn every_list_is_its_records() {
        for case in 0..20_000u64 {
            let mut rng = SplitMix64::new(case);
            let mut data: Vec<u8> = (0..rng.below(24)).map(|_| rng.below(256) as u8).collect();
            if let Some(first) = data.first_mut() {
                *first %= 2;
            }
            if let Err(why) = a_list_is_its_records(&data) {
                panic!("seed {case}: {why}");
            }
        }
    }

    #[test]
    fn the_fuzzers_inputs_are_lists_of_records() {
        let kept =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/worktrees");
        let mut read = 0;
        for file in std::fs::read_dir(&kept).unwrap() {
            let file = file.unwrap().path();
            if let Err(why) = a_list_is_its_records(&std::fs::read(&file).unwrap()) {
                panic!("{}: {why}", file.display());
            }
            read += 1;
        }
        assert!(read > 0, "{} is empty", kept.display());
    }
}
