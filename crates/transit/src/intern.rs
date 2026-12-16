//! String interner shared by GTFS loading and timetable building: id 0 is always
//! the empty string.

use std::collections::HashMap;
use std::sync::Arc;

pub(crate) struct Interner {
    strings: Vec<Arc<str>>,
    index: HashMap<Arc<str>, u32>,
}

impl Interner {
    pub(crate) fn new() -> Self {
        Self {
            strings: vec![Arc::from("")],
            index: HashMap::new(),
        }
    }

    pub(crate) fn get(&mut self, s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        if let Some(&i) = self.index.get(s) {
            return i;
        }
        let id = self.strings.len() as u32;
        let shared: Arc<str> = Arc::from(s);
        self.strings.push(Arc::clone(&shared));
        self.index.insert(shared, id);
        id
    }

    pub(crate) fn get_str(&self, id: u32) -> &str {
        self.strings.get(id as usize).map_or("", AsRef::as_ref)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> {
        self.strings.iter().map(AsRef::as_ref)
    }

    pub(crate) fn into_strings(self) -> Vec<String> {
        drop(self.index);
        self.strings.into_iter().map(|s| s.as_ref().to_owned()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interner_deduplicates_and_keeps_zero_empty() {
        let mut intern = Interner::new();
        assert_eq!(intern.get(""), 0);
        assert_eq!(intern.get("Red Line"), 1);
        assert_eq!(intern.get("Bus 13"), 2);
        assert_eq!(intern.get("Red Line"), 1);
        assert_eq!(intern.get(""), 0);
        assert_eq!(intern.get("Metro – École"), 3);

        assert_eq!(intern.get_str(0), "");
        assert_eq!(intern.get_str(1), "Red Line");
        assert_eq!(intern.get_str(99), "");
        assert_eq!(intern.iter().collect::<Vec<_>>(), vec!["", "Red Line", "Bus 13", "Metro – École"]);
        assert_eq!(intern.into_strings(), vec!["", "Red Line", "Bus 13", "Metro – École"]);
    }
}
