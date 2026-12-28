#![no_main]
#[path = "../../crates/branchyard-workspace/src/worktree_list/mod.rs"]
mod worktree_list;

use worktree_list::properties::a_list_is_its_records;

libfuzzer_sys::fuzz_target!(|data: &[u8]| assert_eq!(a_list_is_its_records(data), Ok(())));
