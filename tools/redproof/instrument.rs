//! Writes both versions of every changed function into one source file.

use std::ops::Range;

use crate::sites::{Old, Site};

/// A site id, or [`ALL`], in this variable reverts that change while the process lives.
pub const ARM: &str = "REDPROOF_ARM";
pub const ALL: &str = "all";
/// The file where a process notes the sites it went through.
pub const TRACE: &str = "REDPROOF_TRACE";

/// Where a site ended up in the instrumented file, in 1-based lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub site: usize,
    pub lines: Range<usize>,
}

/// Returns the instrumented source. `sites` all belong to `source`; `revived` is code that
/// every old body gets to see.
pub fn instrument(source: &str, sites: &[&Site], revived: &str) -> (String, Vec<Placed>) {
    let mut ordered = sites.to_vec();
    ordered.sort_by_key(|s| s.function.body.start);
    let mut out = String::with_capacity(source.len() * 2);
    let mut placed = Vec::new();
    let mut from = 0;
    for site in ordered {
        let body = &site.function.body;
        out.push_str(&source[from..body.start]);
        let first = line_count(&out);
        let old = match &site.old {
            Old::Body(text) => format!("{{ {revived}{text} }}"),
            Old::Missing => {
                "{ ::std::panic!(\"redproof: this function did not exist\") }".to_string()
            }
        };
        // The current body goes first so that its line numbers stay true.
        out.push_str(&format!(
            "{{ if !{} {} else {old} }}",
            switch(site.id),
            &source[body.clone()]
        ));
        placed.push(Placed {
            site: site.id,
            lines: first..line_count(&out) + 1,
        });
        from = body.end;
    }
    out.push_str(&source[from..]);
    (out, placed)
}

/// Decided once per process, so a site in a hot loop costs one atomic load.
fn switch(id: usize) -> String {
    format!(
        "{{ static REDPROOF: ::std::sync::OnceLock<bool> = ::std::sync::OnceLock::new(); \
         *REDPROOF.get_or_init(|| {{ \
         if let ::std::option::Option::Some(path) = ::std::env::var_os(\"{TRACE}\") {{ \
         if let ::std::result::Result::Ok(mut file) = ::std::fs::OpenOptions::new()\
         .create(true).append(true).open(path) {{ \
         let _ = ::std::io::Write::write_all(&mut file, b\"{id}\\n\"); }} }} \
         ::std::env::var_os(\"{ARM}\").is_some_and(|arm| arm == \"{id}\" || arm == \"{ALL}\") \
         }}) }}"
    )
}

fn line_count(text: &str) -> usize {
    text.bytes().filter(|b| *b == b'\n').count() + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::index;
    use crate::sites::Changes;

    fn run(old: &str, new: &str) -> (String, Vec<Placed>) {
        let mut changes = Changes::default();
        let before = index(old).unwrap();
        changes.add_file("a.rs", Some((&before, old)), &index(new).unwrap());
        let revived = changes.revived.get("a.rs").map_or("", String::as_str);
        instrument(new, &changes.sites.iter().collect::<Vec<_>>(), revived)
    }

    #[test]
    fn the_result_parses_and_holds_both_bodies() {
        let (text, placed) = run(
            "fn a() -> u8 {\n    1\n}\nfn b() {}\n",
            "fn a() -> u8 {\n    2\n}\nfn b() {}\nfn c() {\n}\n",
        );
        syn::parse_file(&text).unwrap();
        assert!(text.contains("    1\n") && text.contains("    2\n"));
        assert!(text.contains("did not exist"));
        assert_eq!(placed[0].lines, 1..6);
        assert_eq!(placed.len(), 2);
    }

    #[test]
    fn untouched_source_stays_byte_for_byte() {
        let source = "fn a() {}\r\n// ñ\r\n";
        assert_eq!(instrument(source, &[], "").0, source);
    }
}
