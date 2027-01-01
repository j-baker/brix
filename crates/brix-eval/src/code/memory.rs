//! What loaded code takes in memory, for `BRIX_TIMINGS`.

use std::fmt;
use std::mem::{size_of, size_of_val};

use super::LinkedCode;

#[derive(Clone, Debug, Default)]
pub struct CodeMemory {
    pub files: usize,
    /// Each table's name, its entries and its bytes, including what only these
    /// entries refer to.
    tables: [(&'static str, usize, usize); 8],
    /// Slots for compiled expressions, and how many have one.
    pub slots: usize,
    pub compiled: usize,
    /// Bytes of these slots, of what is in them, and of the table of pages.
    pub compiled_bytes: usize,
}

impl CodeMemory {
    pub(crate) fn add(&mut self, code: &LinkedCode<'_>) {
        self.files += 1;
        let text: usize = code.strings.iter().map(|text| text.len()).sum();
        let sets = code.attr_sets.iter().map(|set| {
            size_of_val(set.attrs)
                + size_of_val(set.id_order)
                + size_of_val(set.dynamic_attrs)
                + size_of_val(set.inherit_from)
        });
        let formals = code.lambdas.iter().filter_map(|l| l.formals.as_ref());
        let formals = formals.map(|f| size_of_val(f.formals) + size_of_val(f.id_order));
        let tables = [
            ("nodes", code.nodes.len(), size_of_val(code.nodes)),
            (
                "strings",
                code.strings.len(),
                size_of_val(code.strings) + text,
            ),
            (
                "attribute sets",
                code.attr_sets.len(),
                size_of_val(code.attr_sets) + sets.sum::<usize>(),
            ),
            (
                "functions",
                code.lambdas.len(),
                size_of_val(code.lambdas) + formals.sum::<usize>(),
            ),
            (
                "attribute names",
                code.attr_names.len(),
                size_of_val(code.attr_names),
            ),
            (
                "list elements and arguments",
                code.node_lists.len(),
                size_of_val(code.node_lists),
            ),
            ("string parts", code.parts.len(), size_of_val(code.parts)),
            ("files", 1, size_of::<LinkedCode<'_>>()),
        ];
        for (sum, (name, entries, bytes)) in self.tables.iter_mut().zip(tables) {
            sum.0 = name;
            sum.1 += entries;
            sum.2 += bytes;
        }
    }

    pub fn nodes(&self) -> usize {
        self.tables[0].1
    }
}

impl fmt::Display for CodeMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "code: {} files; {} slots, {} compiled, {} bytes for both",
            self.files, self.slots, self.compiled, self.compiled_bytes
        )?;
        for (name, entries, bytes) in self.tables.iter().filter(|table| table.1 != 0) {
            write!(f, "\n  code {name}: {entries}, {bytes} bytes")?;
        }
        Ok(())
    }
}
