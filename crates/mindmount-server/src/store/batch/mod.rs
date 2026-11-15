use std::collections::HashSet;

use mindmount_proto::path::FsPath;

mod bulk;
mod lookup;
mod prefetch;
mod read;
mod run;

pub use bulk::{
    DELETE_NODES_SQL, KEY_HOLDERS_SQL, insert_files_returning_sql, update_files_returning_sql,
};
pub use lookup::lookup;
pub use prefetch::BATCH_PREFETCH_SQL;
pub use read::read_batch;
pub use run::{BatchRun, ItemDone, check_batch_shape, check_item_count, run_batch};

/// The lowest index whose path is an ancestor of another path in `paths`: writing a file
/// there would put a file above another node.
fn first_nesting_ancestor<'a>(paths: impl Iterator<Item = &'a FsPath> + Clone) -> Option<usize> {
    let ancestors: HashSet<FsPath> = paths.clone().flat_map(FsPath::ancestors).collect();
    paths.into_iter().position(|path| ancestors.contains(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_nesting_ancestor_is_the_lowest_index_above_another_path() {
        let cases: [(&[&str], Option<usize>); 4] = [
            (&["/a.md", "/b.md"], None),
            (&["/a/b.md", "/a"], Some(1)),
            (&["/x", "/a", "/a/b/c.md"], Some(1)),
            (&["/ab.md", "/a"], None),
        ];
        for (raw, expected) in cases {
            let paths: Vec<FsPath> = raw
                .iter()
                .map(|path| FsPath::parse(path).unwrap())
                .collect();
            assert_eq!(first_nesting_ancestor(paths.iter()), expected, "{raw:?}");
        }
    }
}
