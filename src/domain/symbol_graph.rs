//! Derivation of the symbol graph from the working tree's current per-file
//! observations (docs/REFACTOR.md D8).
//!
//! Everything here is a pure function of the observations it is given: the
//! same files always derive the same edges and imports, however they were
//! ingested. That is what makes an incremental ingest equal a clean rebuild.
//! Ambiguous choices (two symbols with one name in a file) are broken by
//! position, never by storage order.

use std::collections::{BTreeMap, HashMap, HashSet};

/// A symbol of a current file version.
#[derive(Debug, Clone)]
pub struct ObsSymbol {
    pub id: String,
    pub file_id: String,
    pub name: String,
    pub kind: String,
    pub line: i64,
    pub end_line: i64,
}

/// A raw reference as the extractor recorded it.
#[derive(Debug, Clone)]
pub struct ObsRef {
    pub file_id: String,
    pub from_name: String,
    pub to_name: String,
    pub to_file: Option<String>,
    pub edge_type: String,
    pub recv: Option<String>,
}

/// A local `var -> type` binding inside `scope` (a function name).
#[derive(Debug, Clone)]
pub struct ObsBinding {
    pub file_id: String,
    pub scope: String,
    pub var: String,
    pub type_name: String,
}

/// The current observations of one repository.
#[derive(Debug, Default)]
pub struct Observations {
    /// `file_id -> repo-relative path` for every current file.
    pub files: HashMap<String, String>,
    pub symbols: Vec<ObsSymbol>,
    /// In extraction order per file.
    pub refs: Vec<ObsRef>,
    pub bindings: Vec<ObsBinding>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DerivedEdge {
    pub from_id: String,
    pub to_id: Option<String>,
    pub to_name: Option<String>,
    pub edge_type: String,
    pub confidence: f64,
    pub resolution: &'static str,
}

impl DerivedEdge {
    /// Identity used to reconcile against stored rows.
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{:.2}",
            self.from_id,
            self.edge_type,
            self.to_id.as_deref().unwrap_or(""),
            self.to_name.as_deref().unwrap_or(""),
            self.resolution,
            self.confidence
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DerivedImport {
    pub from_file_id: String,
    pub imported_name: String,
    pub module_spec: Option<String>,
    pub to_file_id: Option<String>,
    pub to_symbol_id: Option<String>,
}

impl DerivedImport {
    /// Identity used to reconcile against stored rows.
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.from_file_id,
            self.imported_name,
            self.module_spec.as_deref().unwrap_or(""),
            self.to_file_id.as_deref().unwrap_or(""),
            self.to_symbol_id.as_deref().unwrap_or("")
        )
    }
}

/// Candidate repo-relative file paths a module specifier could resolve to.
/// `from_rel` is the importing file's repo-relative path; `spec` is the raw
/// specifier (`./foo`, `../bar/baz`, `foo/bar`, `foo.bar` already slash-normalised
/// by the extractor).
pub fn module_spec_candidates(from_rel: &str, spec: &str) -> Vec<String> {
    use std::path::Path;
    let base = if spec.starts_with('.') || spec.starts_with('/') {
        Path::new(from_rel)
            .parent()
            .map(|p| p.join(spec).to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| spec.replace('\\', "/"))
    } else {
        spec.replace('\\', "/")
    };
    // Normalise `a/b/../c` → `a/c` and strip `./` segments.
    let mut parts: Vec<&str> = Vec::new();
    for seg in base.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let s = parts.join("/");
    [
        s.clone(),
        format!("{s}.ts"),
        format!("{s}.tsx"),
        format!("{s}.js"),
        format!("{s}.jsx"),
        format!("{s}.mjs"),
        format!("{s}.py"),
        format!("{s}.rb"),
        format!("{s}.go"),
        format!("{s}.java"),
        format!("{s}.rs"),
        format!("{s}/index.ts"),
        format!("{s}/index.js"),
        format!("{s}/__init__.py"),
        format!("{s}/mod.rs"),
    ]
    .into_iter()
    .filter(|c| !c.is_empty())
    .collect()
}

/// Derive the call graph (`contains`, `calls`, `imports`, `inherits`,
/// `implements`, `uses_type` edges) and the resolved import table.
///
/// Resolution tiers for a reference, best first: receiver-type (0.9) >
/// same-file (0.95) > import (0.9) > module-path (0.8) > repo-wide unique
/// name (0.6) > unresolved (0.3). A reference records the caller's name but not
/// its position, so where two functions of one file share a name, an edge from
/// it, or into it by name alone, is a guess: it is kept at 0.4
/// (`ambiguous-caller`, `ambiguous-target`) and no walk follows it.
pub fn derive(obs: &Observations) -> (Vec<DerivedEdge>, Vec<DerivedImport>) {
    // Symbols per file in position order; the first symbol of a name in a
    // file stands for that name.
    let mut by_file: BTreeMap<&str, Vec<&ObsSymbol>> = BTreeMap::new();
    for s in &obs.symbols {
        by_file.entry(s.file_id.as_str()).or_default().push(s);
    }
    for syms in by_file.values_mut() {
        syms.sort_by(|a, b| (a.line, a.end_line, &a.name).cmp(&(b.line, b.end_line, &b.name)));
    }
    let mut local: HashMap<(&str, &str), &str> = HashMap::new();
    // (file, name) of functions defined more than once in the file.
    let mut seen_fn: HashSet<(&str, &str)> = HashSet::new();
    let mut ambiguous: HashSet<(&str, &str)> = HashSet::new();
    let mut file_of: HashMap<&str, &str> = HashMap::new();
    for (file, syms) in &by_file {
        for s in syms {
            local.entry((*file, s.name.as_str())).or_insert(s.id.as_str());
            file_of.insert(s.id.as_str(), *file);
            let callable = s.kind.contains("function") || s.kind.contains("method");
            if callable && !seen_fn.insert((*file, s.name.as_str())) {
                ambiguous.insert((*file, s.name.as_str()));
            }
        }
    }
    let mut name_count: HashMap<&str, Vec<&str>> = HashMap::new();
    for s in &obs.symbols {
        name_count.entry(s.name.as_str()).or_default().push(s.id.as_str());
    }
    let path_to_file: HashMap<&str, &str> = obs
        .files
        .iter()
        .map(|(id, path)| (path.as_str(), id.as_str()))
        .collect();
    let resolve_spec = |from_file: &str, spec: &str| -> Option<&str> {
        let from_rel = obs.files.get(from_file)?;
        module_spec_candidates(from_rel, spec)
            .iter()
            .find_map(|c| path_to_file.get(c.as_str()).copied())
    };

    let mut edges: Vec<DerivedEdge> = Vec::new();

    // `contains`: line-range nesting within a file.
    let mut members: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
    for syms in by_file.values() {
        for outer in syms {
            for inner in syms {
                if outer.id != inner.id
                    && outer.line < inner.line
                    && outer.end_line >= inner.end_line
                {
                    edges.push(DerivedEdge {
                        from_id: outer.id.clone(),
                        to_id: Some(inner.id.clone()),
                        to_name: None,
                        edge_type: "contains".to_string(),
                        confidence: 1.0,
                        resolution: "contains",
                    });
                    members
                        .entry((outer.name.as_str(), inner.name.as_str()))
                        .or_default()
                        .push(inner.id.as_str());
                }
            }
        }
    }
    for ids in members.values_mut() {
        ids.sort();
        ids.dedup();
    }

    // Imports, and the per-file import lookup used by the `import` tier.
    let mut imports: Vec<DerivedImport> = Vec::new();
    // (importing file, name) -> (resolved file, resolved symbol)
    type ImportTarget<'a> = (Option<&'a str>, Option<&'a str>);
    let mut import_map: HashMap<(&str, &str), ImportTarget> = HashMap::new();
    for r in obs.refs.iter().filter(|r| r.edge_type == "imports") {
        if r.to_name.is_empty() || r.to_name == "*" {
            continue;
        }
        let to_file = r.to_file.as_deref().and_then(|spec| resolve_spec(&r.file_id, spec));
        let to_symbol = to_file.and_then(|f| local.get(&(f, r.to_name.as_str())).copied());
        imports.push(DerivedImport {
            from_file_id: r.file_id.clone(),
            imported_name: r.to_name.clone(),
            module_spec: r.to_file.clone(),
            to_file_id: to_file.map(str::to_string),
            to_symbol_id: to_symbol.map(str::to_string),
        });
        import_map
            .entry((r.file_id.as_str(), r.to_name.as_str()))
            .or_insert((to_file, to_symbol));
    }

    let binding_type: HashMap<(&str, &str, &str), &str> = obs
        .bindings
        .iter()
        .map(|b| {
            (
                (b.file_id.as_str(), b.scope.as_str(), b.var.as_str()),
                b.type_name.as_str(),
            )
        })
        .collect();

    for r in &obs.refs {
        let file = r.file_id.as_str();
        let Some(from_id) = local.get(&(file, r.from_name.as_str())).copied() else {
            continue;
        };
        let to = r.to_name.as_str();
        let mut resolved: Option<(&str, f64, &'static str)> = None;

        // The receiver's type says which of several same-named methods is meant.
        if r.edge_type == "calls" {
            if let Some(ty) = r
                .recv
                .as_deref()
                .and_then(|recv| binding_type.get(&(file, r.from_name.as_str(), recv)))
            {
                if let Some([only]) = members.get(&(*ty, to)).map(|v| v.as_slice()) {
                    resolved = Some((only, 0.9, "receiver-type"));
                }
            }
        }
        if resolved.is_none() {
            resolved = local.get(&(file, to)).map(|id| (*id, 0.95, "same-file"));
        }
        if resolved.is_none() {
            if let Some((fid, sid)) = import_map.get(&(file, to)).copied() {
                let target = sid.or_else(|| fid.and_then(|f| local.get(&(f, to)).copied()));
                resolved = target.map(|id| (id, 0.9, "import"));
            }
        }
        if resolved.is_none() {
            if let Some(fid) = r.to_file.as_deref().and_then(|spec| resolve_spec(file, spec)) {
                resolved = local.get(&(fid, to)).map(|id| (*id, 0.8, "module-path"));
            }
        }
        if resolved.is_none() {
            if let Some([only]) = name_count.get(to).map(|v| v.as_slice()) {
                resolved = Some((only, 0.6, "unique-name"));
            }
        }
        if let Some((id, _, how)) = resolved {
            let target_file = file_of.get(id).copied().unwrap_or(file);
            if ambiguous.contains(&(file, r.from_name.as_str())) {
                resolved = Some((id, 0.4, "ambiguous-caller"));
            } else if how != "receiver-type" && ambiguous.contains(&(target_file, to)) {
                resolved = Some((id, 0.4, "ambiguous-target"));
            }
        }
        let (to_id, confidence, resolution) = match resolved {
            Some((id, c, how)) => (Some(id.to_string()), c, how),
            None => (None, 0.3, "unresolved"),
        };
        edges.push(DerivedEdge {
            from_id: from_id.to_string(),
            to_id,
            to_name: Some(r.to_name.clone()),
            edge_type: r.edge_type.clone(),
            confidence,
            resolution,
        });
    }

    dedup_by_key(&mut edges, DerivedEdge::key);
    dedup_by_key(&mut imports, DerivedImport::key);
    (edges, imports)
}

fn dedup_by_key<T>(items: &mut Vec<T>, key: impl Fn(&T) -> String) {
    let mut seen = HashSet::new();
    items.retain(|i| seen.insert(key(i)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(id: &str, file: &str, name: &str, line: i64, end: i64) -> ObsSymbol {
        ObsSymbol {
            id: id.into(),
            file_id: file.into(),
            name: name.into(),
            kind: "function".into(),
            line,
            end_line: end,
        }
    }

    fn call(file: &str, from: &str, to: &str) -> ObsRef {
        ObsRef {
            file_id: file.into(),
            from_name: from.into(),
            to_name: to.into(),
            to_file: None,
            edge_type: "calls".into(),
            recv: None,
        }
    }

    fn obs(symbols: Vec<ObsSymbol>, refs: Vec<ObsRef>) -> Observations {
        Observations {
            files: [("f1", "a.rs"), ("f2", "b.rs")]
                .iter()
                .map(|(i, p)| (i.to_string(), p.to_string()))
                .collect(),
            symbols,
            refs,
            bindings: vec![],
        }
    }

    #[test]
    fn same_named_symbols_stay_distinct_and_nest() {
        // Two `new` inside two impls of one file are two symbols, each
        // contained by its own impl.
        let o = obs(
            vec![
                sym("a", "f1", "A", 1, 5),
                sym("a_new", "f1", "new", 2, 4),
                sym("b", "f1", "B", 6, 10),
                sym("b_new", "f1", "new", 7, 9),
            ],
            vec![],
        );
        let (edges, _) = derive(&o);
        let contains: Vec<(&str, &str)> = edges
            .iter()
            .map(|e| (e.from_id.as_str(), e.to_id.as_deref().unwrap()))
            .collect();
        assert_eq!(contains, [("a", "a_new"), ("b", "b_new")]);
    }

    #[test]
    fn tiers_prefer_same_file_then_unique_name() {
        let o = obs(
            vec![
                sym("caller", "f1", "caller", 1, 3),
                sym("local", "f1", "helper", 5, 6),
                sym("remote", "f2", "helper", 1, 2),
                sym("only", "f2", "solo", 3, 4),
            ],
            vec![
                call("f1", "caller", "helper"),
                call("f1", "caller", "solo"),
                call("f1", "caller", "println"),
            ],
        );
        let (edges, _) = derive(&o);
        let got: Vec<(Option<&str>, &str)> = edges
            .iter()
            .map(|e| (e.to_id.as_deref(), e.resolution))
            .collect();
        assert_eq!(
            got,
            [
                (Some("local"), "same-file"),
                (Some("only"), "unique-name"),
                (None, "unresolved")
            ]
        );
    }

    #[test]
    fn derivation_is_independent_of_input_order() {
        let symbols = vec![
            sym("x1", "f1", "x", 1, 2),
            sym("x2", "f1", "x", 3, 4),
            sym("caller", "f2", "caller", 1, 9),
        ];
        let refs = vec![call("f2", "caller", "x"), call("f1", "x", "caller")];
        let a = derive(&obs(symbols.clone(), refs.clone()));
        let mut rev_symbols = symbols;
        rev_symbols.reverse();
        let b = derive(&obs(rev_symbols, refs));
        assert_eq!(a, b);
    }

    #[test]
    fn a_name_two_functions_share_is_not_resolved_with_certainty() {
        let mut obs = Observations::default();
        obs.files.insert("f".into(), "src/a.rs".into());
        obs.symbols = vec![
            sym("first", "f", "new", 1, 2),
            sym("second", "f", "new", 4, 5),
            sym("user", "f", "user", 7, 8),
            sym("helper", "f", "helper", 10, 11),
        ];
        obs.refs = vec![call("f", "user", "new"), call("f", "new", "helper")];
        let (edges, _) = derive(&obs);
        let how: Vec<(&str, f64)> = edges
            .iter()
            .map(|e| (e.resolution, e.confidence))
            .collect();
        assert_eq!(how, [("ambiguous-target", 0.4), ("ambiguous-caller", 0.4)]);
    }
}
