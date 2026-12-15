// SPDX-License-Identifier: MIT
//! [`Tree`]: the host paths of every [`Input`], resolved. Two sources: an install root ([`Tree::at_root`]) and a build dir's mapping ([`Tree::from_sources`], the harness).
//! A missing entry is [`Error::Missing`] naming the input and its place in the install root.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::table::{
    ABIS, BOOT_DIR, BOOT_JARS, COMPONENTS, Component, FILES_DIR, Input, KEYBOARD_FILES, Kind,
    keyboard_path,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("install table: no path for {input}")]
    Missing { input: Input },
    #[error("{}: not an install root ({what} missing)", root.display())]
    NotInstalled { root: PathBuf, what: &'static str },
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}: {what}", path.display())]
    Malformed { path: PathBuf, what: String },
}

/// One device ABI of the tree: the ABI name an app declares and the instruction set that runs it (`--abi <abi>=<isa>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Abi {
    pub abi: String,
    pub isa: String,
}

/// The resolved inputs of one atld command: a path per [`Input`] of the installed components, the boot jars, the device ABIs and the files atld places in the runtime root.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    paths: BTreeMap<Input, PathBuf>,
    /// `--boot-jar`, in order.
    pub boot: Vec<PathBuf>,
    pub abis: Vec<Abi>,
    /// `--file <host>=<android path>`: the platform's files (the media stack, permissions, the apps of the partitions, the GL driver, the guest).
    pub placed: Vec<(PathBuf, String)>,
    /// The keyboard files, a `--file` row each after the fonts ([`KEYBOARD_FILES`]).
    pub keyboards: Vec<(PathBuf, String)>,
}

impl Tree {
    /// The tree whose every input of `components` (and of `Base`) is `source(input)`; `None` is [`Error::Missing`].
    pub fn from_sources(
        components: &[Component],
        mut source: impl FnMut(Input) -> Option<PathBuf>,
    ) -> Result<Tree, Error> {
        let mut tree = Tree::default();
        tree.add_component(Component::Base, &mut source)?;
        for &c in components.iter().filter(|c| **c != Component::Base) {
            tree.add_component(c, &mut source)?;
        }
        Ok(tree)
    }

    /// Adds every input of `component`.
    pub fn add_component(
        &mut self,
        component: Component,
        mut source: impl FnMut(Input) -> Option<PathBuf>,
    ) -> Result<(), Error> {
        for input in Input::ALL
            .into_iter()
            .filter(|i| i.component() == component)
        {
            let path = source(input).ok_or(Error::Missing { input })?;
            self.paths.insert(input, path);
        }
        Ok(())
    }

    /// The tree an install root holds: the components its `share/atl/components` names, each input at [`Input::rel`] (it must exist), the boot jars, the ABIs and the placed files.
    pub fn at_root(root: &Path) -> Result<Tree, Error> {
        let io = |path: &Path| {
            let path = path.to_path_buf();
            move |source| Error::Io { path, source }
        };
        let components = root.join(COMPONENTS);
        let text = std::fs::read_to_string(&components).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotInstalled {
                    root: root.to_path_buf(),
                    what: COMPONENTS,
                }
            } else {
                io(&components)(e)
            }
        })?;
        let mut names = Vec::new();
        for name in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            names.push(Component::from_name(name).ok_or_else(|| Error::Malformed {
                path: components.clone(),
                what: format!("unknown component `{name}`"),
            })?);
        }
        let mut tree = Tree::from_sources(&names, |input| {
            let path = root.join(input.rel());
            match input.kind() {
                Kind::File => path.is_file(),
                Kind::Dir => path.is_dir(),
            }
            .then_some(path)
        })?;
        let boot = root.join(BOOT_JARS);
        let list = std::fs::read_to_string(&boot).map_err(io(&boot))?;
        tree.boot = list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|jar| root.join(BOOT_DIR).join(jar))
            .collect();
        let abis = root.join(ABIS);
        let list = std::fs::read_to_string(&abis).map_err(io(&abis))?;
        for line in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let (abi, isa) = line.split_once('=').ok_or_else(|| Error::Malformed {
                path: abis.clone(),
                what: format!("`{line}` is not abi=isa"),
            })?;
            tree.abis.push(Abi {
                abi: abi.to_owned(),
                isa: isa.to_owned(),
            });
        }
        let files = root.join(FILES_DIR);
        let mut rows = Vec::new();
        walk(&files, &files, &mut rows)?;
        let keyboard_at: Vec<String> = KEYBOARD_FILES
            .iter()
            .map(|(file, dir)| keyboard_path(file, dir))
            .collect();
        // keyboards in the table's order, whatever the walk's
        for at in &keyboard_at {
            if let Some(i) = rows.iter().position(|(_, a)| a == at) {
                tree.keyboards.push(rows.remove(i));
            }
        }
        tree.placed = rows;
        Ok(tree)
    }

    pub fn get(&self, input: Input) -> Option<&Path> {
        self.paths.get(&input).map(PathBuf::as_path)
    }

    /// The path of `input`, which the tree must hold.
    pub fn path(&self, input: Input) -> Result<&Path, Error> {
        self.get(input).ok_or(Error::Missing { input })
    }

    pub fn set(&mut self, input: Input, path: PathBuf) {
        self.paths.insert(input, path);
    }

    pub fn remove(&mut self, input: Input) -> Option<PathBuf> {
        self.paths.remove(&input)
    }

    /// The paths held, in table order.
    pub fn paths(&self) -> impl Iterator<Item = (Input, &Path)> {
        self.paths.iter().map(|(i, p)| (*i, p.as_path()))
    }

    /// The components whose inputs the tree holds all of.
    pub fn components(&self) -> Vec<Component> {
        Component::ALL
            .into_iter()
            .filter(|c| {
                Input::ALL
                    .into_iter()
                    .filter(|i| i.component() == *c)
                    .all(|i| self.paths.contains_key(&i))
            })
            .collect()
    }
}

/// The regular files below `dir` (one `--file` row each: host path, `/` + the path below `base`), each dir in name order.
fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) -> Result<(), Error> {
    let io = |source| Error::Io {
        path: dir.to_path_buf(),
        source,
    };
    let mut entries = std::fs::read_dir(dir)
        .map_err(io)?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(io)?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let host = e.path();
        if host.is_dir() {
            walk(base, &host, out)?;
        } else {
            let rel = host.strip_prefix(base).unwrap_or(&host);
            out.push((host.clone(), format!("/{}", rel.display())));
        }
    }
    Ok(())
}
