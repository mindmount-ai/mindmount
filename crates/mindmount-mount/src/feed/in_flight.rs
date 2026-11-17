//! The requests in flight that a feed line can race (spec decision 5, second guard; "Left to
//! the plan": where the in-flight marks live). A request registers before it is sent and
//! unregisters when its answer is stored; a line that arrives in between and covers the
//! request marks it raced, and its answer then stays on the freshness window.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mindmount_proto::feed::Line;
use mindmount_proto::path::FsPath;

/// What a request in flight asks about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asks {
    /// One path (`stat`).
    Path(FsPath),
    /// A folder's listing, all of its pages from the first page's request.
    Listing(FsPath),
    /// Everything below a folder (a subtree read).
    Subtree(FsPath),
}

impl Asks {
    /// Whether `line` covers what this request asks: a line for the path, a line for a name in
    /// the listed folder, or a `gone`, `relist` or `ended` for a folder above (decision 5).
    fn covered_by(&self, line: &Line) -> bool {
        match line {
            Line::Entry { path, .. } => self.asks_name(path),
            Line::Gone { path } => self.asks_name(path) || self.is_at_or_below(path),
            Line::Relist { folder } | Line::Ended { folder, .. } => {
                self.is_at_or_below(folder) || self.subtree_holds(folder)
            }
        }
    }

    /// The request's answer says something about `path` itself.
    fn asks_name(&self, path: &FsPath) -> bool {
        match self {
            Asks::Path(asked) => asked == path,
            Asks::Listing(folder) => path.parent().as_ref() == Some(folder),
            Asks::Subtree(root) => path.is_same_or_descendant_of(root),
        }
    }

    /// The request is about `folder` or something below it.
    fn is_at_or_below(&self, folder: &FsPath) -> bool {
        let (Asks::Path(asked) | Asks::Listing(asked) | Asks::Subtree(asked)) = self;
        asked.is_same_or_descendant_of(folder)
    }

    /// A subtree read whose answer holds `folder`.
    fn subtree_holds(&self, folder: &FsPath) -> bool {
        matches!(self, Asks::Subtree(root) if folder.is_same_or_descendant_of(root))
    }
}

#[derive(Default)]
struct Marks {
    next: u64,
    marks: HashMap<u64, Mark>,
}

struct Mark {
    asks: Asks,
    raced: bool,
}

/// The requests in flight, shared by the requests and the feed task.
#[derive(Default, Clone)]
pub struct InFlight {
    marks: Arc<Mutex<Marks>>,
}

impl InFlight {
    /// Registers a request about to be sent; it stays registered until the guard is dropped,
    /// after its answer is stored.
    pub fn track(&self, asks: Asks) -> InFlightGuard {
        let mut marks = self.marks.lock().unwrap();
        let id = marks.next;
        marks.next += 1;
        marks.marks.insert(id, Mark { asks, raced: false });
        InFlightGuard {
            marks: Arc::clone(&self.marks),
            id,
        }
    }

    /// `line` arrived: every request in flight it covers is raced. Called before the line is
    /// applied to any cache, so an answer stored after the line was applied is always raced.
    pub fn line_arrived(&self, line: &Line) {
        let mut marks = self.marks.lock().unwrap();
        for mark in marks.marks.values_mut() {
            if mark.asks.covered_by(line) {
                mark.raced = true;
            }
        }
    }
}

/// One request in flight. Read `raced` when its answer is stored.
pub struct InFlightGuard {
    marks: Arc<Mutex<Marks>>,
    id: u64,
}

impl InFlightGuard {
    /// A line covering this request arrived since it was registered.
    pub fn raced(&self) -> bool {
        self.marks
            .lock()
            .unwrap()
            .marks
            .get(&self.id)
            .is_some_and(|mark| mark.raced)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.marks.lock().unwrap().marks.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::feed::EndReason;

    use super::*;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn gone(raw: &str) -> Line {
        Line::Gone { path: path(raw) }
    }

    fn relist(raw: &str) -> Line {
        Line::Relist { folder: path(raw) }
    }

    fn raced_by(asks: Asks, line: &Line) -> bool {
        let in_flight = InFlight::default();
        let guard = in_flight.track(asks);
        in_flight.line_arrived(line);
        guard.raced()
    }

    #[test]
    fn a_line_for_the_path_races_its_stat() {
        assert!(raced_by(Asks::Path(path("/p/f")), &gone("/p/f")));
        assert!(!raced_by(Asks::Path(path("/p/f")), &gone("/p/g")));
    }

    #[test]
    fn a_line_for_a_name_in_the_folder_races_its_listing() {
        assert!(raced_by(Asks::Listing(path("/p")), &gone("/p/f")));
        assert!(!raced_by(Asks::Listing(path("/p")), &gone("/q/f")));
        assert!(!raced_by(Asks::Listing(path("/p")), &gone("/p/d/f")));
    }

    #[test]
    fn a_folder_line_above_races_everything_below() {
        assert!(raced_by(Asks::Path(path("/p/d/f")), &gone("/p/d")));
        assert!(raced_by(Asks::Path(path("/p/d/f")), &relist("/p")));
        let ended = Line::Ended {
            folder: path("/p"),
            reason: EndReason::Link,
        };
        assert!(raced_by(Asks::Listing(path("/p/d")), &ended));
        assert!(!raced_by(Asks::Path(path("/q/f")), &relist("/p")));
    }

    #[test]
    fn any_line_inside_a_subtree_races_its_read() {
        assert!(raced_by(Asks::Subtree(path("/t")), &gone("/t/a/b")));
        assert!(raced_by(Asks::Subtree(path("/t")), &relist("/t/a")));
        assert!(!raced_by(Asks::Subtree(path("/t")), &gone("/u/a")));
    }

    #[test]
    fn a_finished_request_is_forgotten() {
        let in_flight = InFlight::default();
        drop(in_flight.track(Asks::Path(path("/f"))));
        assert!(in_flight.marks.lock().unwrap().marks.is_empty());
    }
}
