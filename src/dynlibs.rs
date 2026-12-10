//! Dynamic-library metadata derived from Portage `NEEDED.ELF.2` records.
//!
//! This is the typed boundary between generated ELF metadata and future VDB,
//! depclean, and preserved-libraries integration. It deliberately does not run
//! a shell or inspect the host root.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Component, Path, PathBuf};
use std::{fmt, fs, io};

use crate::dep::SonameAtom;
use crate::util::normalize_path;

const MAX_NEEDED_ENTRY_BYTES: usize = 64 * 1024;
const MAX_EXCLUDE_BYTES: usize = 16 * 1024;
const MAX_EXCLUDE_PATTERNS: usize = 256;
const MAX_SYMLINKS: usize = 40;

/// A deterministic error from dynamic-library metadata parsing or lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynlibError {
    InvalidEntry(String),
    InvalidExcludes(String),
    MissingAbiCategory { filename: String },
    UnknownObject { path: String },
}

impl fmt::Display for DynlibError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEntry(reason) => write!(f, "invalid NEEDED.ELF.2 entry: {reason}"),
            Self::InvalidExcludes(reason) => write!(f, "invalid SONAME exclusion list: {reason}"),
            Self::MissingAbiCategory { filename } => {
                write!(f, "missing ABI category for dynamic object: {filename}")
            }
            Self::UnknownObject { path } => write!(f, "dynamic object is not indexed: {path}"),
        }
    }
}

impl Error for DynlibError {}

/// One structured line from Portage `NEEDED.ELF.2` metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeededElfEntry {
    pub arch: String,
    pub filename: String,
    pub soname: Option<String>,
    pub runpaths: Vec<String>,
    pub needed: Vec<String>,
    pub multilib_category: Option<String>,
}

impl NeededElfEntry {
    /// Parses one bounded semicolon-delimited `NEEDED.ELF.2` record.
    ///
    /// Portage requires five fields, accepts an optional sixth ABI category,
    /// and ignores later extension fields. The caller supplies one line without
    /// a trailing newline.
    pub fn parse(line: &str) -> Result<Self, DynlibError> {
        if line.len() > MAX_NEEDED_ENTRY_BYTES {
            return Err(DynlibError::InvalidEntry(format!(
                "record is {} bytes; maximum is {MAX_NEEDED_ENTRY_BYTES}",
                line.len()
            )));
        }
        if line.contains('\0') {
            return Err(DynlibError::InvalidEntry(
                "record contains a null byte".to_string(),
            ));
        }
        if line.contains(['\n', '\r']) {
            return Err(DynlibError::InvalidEntry(
                "expected exactly one line".to_string(),
            ));
        }

        let fields: Vec<&str> = line.splitn(7, ';').collect();
        if fields.len() < 5 {
            return Err(DynlibError::InvalidEntry(format!(
                "expected at least 5 fields, got {}",
                fields.len()
            )));
        }

        let rpaths = if fields[3] == "  -  " { "" } else { fields[3] };
        Ok(Self {
            arch: fields[0].to_string(),
            filename: fields[1].to_string(),
            soname: (!fields[2].is_empty()).then(|| fields[2].to_string()),
            runpaths: rpaths
                .split(':')
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect(),
            needed: fields[4]
                .split(',')
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect(),
            multilib_category: fields
                .get(5)
                .filter(|value| !value.is_empty())
                .map(|value| (*value).to_string()),
        })
    }
}

/// `str(NeededEntry)` (util/_dyn_libs/NeededEntry.py:73-90): the line
/// `_post_src_install_soname_symlinks` writes back to NEEDED.ELF.2, with
/// its multilib category, newline-terminated.
impl fmt::Display for NeededElfEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{};{};{};{};{};{}",
            self.arch,
            self.filename,
            self.soname.as_deref().unwrap_or_default(),
            self.runpaths.join(":"),
            self.needed.join(","),
            self.multilib_category.as_deref().unwrap_or_default(),
        )
    }
}

/// The ELF header fields `compute_multilib_category` reads
/// (portage.util.elf.header.ELFHeader). `e_machine` and `e_flags` are None
/// when the class or data encoding is not one Portage knows (header.py:33-48).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfHeader {
    pub ei_class: u8,
    pub e_machine: Option<u16>,
    pub e_flags: Option<u32>,
}

const EI_CLASS: u64 = 4;
const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELFDATA2MSB: u8 = 2;
const E_MACHINE: u64 = 18;
const E_ENTRY: u64 = 24;

impl ElfHeader {
    /// ELFHeader.read (util/elf/header.py:23-62): EI_CLASS and EI_DATA, then
    /// e_machine and e_flags (at E_ENTRY + 3 * sizeof(uintN)). A file too
    /// short for a field is an error, as Python's `ord(b"")` and the
    /// decoders raise there.
    pub fn read(file: &mut (impl io::Read + io::Seek)) -> io::Result<Self> {
        fn bytes<const N: usize>(
            file: &mut (impl io::Read + io::Seek),
            offset: u64,
        ) -> io::Result<[u8; N]> {
            let mut buffer = [0; N];
            file.seek(io::SeekFrom::Start(offset))?;
            file.read_exact(&mut buffer)?;
            Ok(buffer)
        }
        let [ei_class, ei_data] = bytes::<2>(file, EI_CLASS)?;
        let width = match ei_class {
            ELFCLASS32 => Some(32),
            ELFCLASS64 => Some(64),
            _ => None,
        };
        let little = match ei_data {
            ELFDATA2LSB => Some(true),
            ELFDATA2MSB => Some(false),
            _ => None,
        };
        let (Some(width), Some(little)) = (width, little) else {
            return Ok(Self {
                ei_class,
                e_machine: None,
                e_flags: None,
            });
        };
        let machine = bytes::<2>(file, E_MACHINE)?;
        let flags = bytes::<4>(file, E_ENTRY + 3 * width / 8)?;
        let (e_machine, e_flags) = if little {
            (u16::from_le_bytes(machine), u32::from_le_bytes(flags))
        } else {
            (u16::from_be_bytes(machine), u32::from_be_bytes(flags))
        };
        Ok(Self {
            ei_class,
            e_machine: Some(e_machine),
            e_flags: Some(e_flags),
        })
    }
}

/// `compute_multilib_category` (dep/soname/multilib_category.py:154-185)
/// with `_machine_prefix_map` (:72-100) and the loong, mips and riscv
/// suffix functions (:120-151): `<prefix>_<suffix>`, or None when the
/// machine or ABI is not a recognized category.
pub fn compute_multilib_category(header: &ElfHeader) -> Option<String> {
    let machine = header.e_machine?;
    let prefix = match machine {
        3 | 62 => "x86",
        4 => "m68k",
        183 | 40 => "arm",
        0x9026 => "alpha",
        224 => "amdgpu",
        113 => "nios2",
        45 | 93 | 195 | 255 | 253 => "arc",
        247 => "bpf",
        50 => "ia64",
        258 => "loong",
        175 => "e2k",
        8 => "mips",
        15 => "hppa",
        20 | 21 => "ppc",
        243 => "riscv",
        22 => "s390",
        42 => "sh",
        2 | 18 | 43 => "sparc",
        _ => return None,
    };
    let flags = header.e_flags.unwrap_or_default();
    let suffix = match prefix {
        // _compute_suffix_loong: EF_LOONGARCH_ABI_MASK (0x07).
        "loong" => match flags & 0x07 {
            0b001 => Some("lp64s"),
            0b010 => Some("lp64f"),
            0b011 => Some("lp64d"),
            0b101 => Some("ilp32s"),
            0b110 => Some("ilp32f"),
            0b111 => Some("ilp32d"),
            _ => None,
        },
        // _compute_suffix_mips: EF_MIPS_ABI (0xF000), then EF_MIPS_ABI2.
        "mips" => match flags & 0x0000_F000 {
            0 if flags & 0x20 != 0 => Some("n32"),
            0 if header.ei_class == ELFCLASS64 => Some("n64"),
            0 => None,
            0x1000 => Some("o32"),
            0x2000 => Some("o64"),
            0x3000 => Some("eabi32"),
            0x4000 => Some("eabi64"),
            _ => None,
        },
        // _compute_suffix_riscv: EF_RISCV_RVC (0x1), EF_RISCV_FLOAT_ABI_DOUBLE (0x4).
        "riscv" => match (header.ei_class, flags) {
            (ELFCLASS64, 0x1) => Some("lp64"),
            (ELFCLASS64, 0x5) => Some("lp64d"),
            (ELFCLASS32, 0x1) => Some("ilp32"),
            (ELFCLASS32, 0x5) => Some("ilp32d"),
            _ => None,
        },
        _ => match header.ei_class {
            ELFCLASS64 => Some("64"),
            // EM_X86_64 with ELFCLASS32 is x32.
            ELFCLASS32 if machine == 62 => Some("x32"),
            ELFCLASS32 => Some("32"),
            _ => None,
        },
    }?;
    Some(format!("{prefix}_{suffix}"))
}

/// Typed PROVIDES and REQUIRES atoms for one package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SonameDeps {
    pub provides: BTreeSet<SonameAtom>,
    pub requires: BTreeSet<SonameAtom>,
}

impl SonameDeps {
    pub fn provides_metadata(&self) -> Option<String> {
        format_metadata(&self.provides)
    }

    pub fn requires_metadata(&self) -> Option<String> {
        format_metadata(&self.requires)
    }
}

/// Derives Portage PROVIDES/REQUIRES metadata for one package.
#[derive(Debug, Clone)]
pub struct SonameDepsProcessor {
    provides_exclude: GlobSet,
    requires_exclude: GlobSet,
    entries: Vec<NeededElfEntry>,
}

impl SonameDepsProcessor {
    pub fn new(provides_exclude: &str, requires_exclude: &str) -> Result<Self, DynlibError> {
        Ok(Self {
            provides_exclude: GlobSet::parse(provides_exclude)?,
            requires_exclude: GlobSet::parse(requires_exclude)?,
            entries: Vec::new(),
        })
    }

    pub fn add(&mut self, entry: NeededElfEntry) -> Result<(), DynlibError> {
        if entry.multilib_category.as_deref().is_none_or(str::is_empty) {
            return Err(DynlibError::MissingAbiCategory {
                filename: entry.filename,
            });
        }
        self.entries.push(entry);
        Ok(())
    }

    pub fn process(&self) -> SonameDeps {
        type Consumers = BTreeSet<BTreeSet<String>>;

        let mut provides: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut unfiltered_provides: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut requires: BTreeMap<String, BTreeMap<String, Consumers>> = BTreeMap::new();
        let mut basenames: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

        for entry in &self.entries {
            let category = entry
                .multilib_category
                .as_deref()
                .expect("validated by add");
            let filename = normalize_path(&entry.filename);
            basenames
                .entry(basename(&filename).to_string())
                .or_default()
                .push((category.to_string(), filename.clone()));

            if !entry.needed.is_empty()
                && !self
                    .requires_exclude
                    .matches(filename.trim_start_matches('/'))
            {
                let runpaths = expanded_runpaths(entry, &filename);
                for soname in &entry.needed {
                    if !self.requires_exclude.matches(soname) {
                        requires
                            .entry(category.to_string())
                            .or_default()
                            .entry(soname.clone())
                            .or_default()
                            .insert(runpaths.clone());
                    }
                }
            }

            if let Some(soname) = &entry.soname {
                unfiltered_provides
                    .entry(category.to_string())
                    .or_default()
                    .insert(soname.clone());
                if !self
                    .provides_exclude
                    .matches(filename.trim_start_matches('/'))
                    && !self.provides_exclude.matches(soname)
                {
                    provides
                        .entry(category.to_string())
                        .or_default()
                        .insert(soname.clone());
                }
            }
        }

        for (category, sonames) in &mut requires {
            let mut remove = Vec::new();
            for (soname, consumers) in sonames.iter_mut() {
                if unfiltered_provides
                    .get(category)
                    .is_some_and(|provided| provided.contains(soname))
                {
                    remove.push(soname.clone());
                    continue;
                }

                if let Some(internal) = basenames.get(soname) {
                    consumers.retain(|runpaths| {
                        !internal.iter().any(|(entry_category, filename)| {
                            entry_category == category && runpaths.contains(&dirname(filename))
                        })
                    });
                    if consumers.is_empty() {
                        remove.push(soname.clone());
                    }
                }
            }
            for soname in remove {
                sonames.remove(&soname);
            }
        }

        SonameDeps {
            provides: flatten_atoms(provides),
            requires: flatten_atoms(
                requires
                    .into_iter()
                    .map(|(category, sonames)| (category, sonames.into_keys().collect()))
                    .collect(),
            ),
        }
    }

    pub fn provides(&self) -> Option<String> {
        self.process().provides_metadata()
    }

    pub fn requires(&self) -> Option<String> {
        self.process().requires_metadata()
    }
}

/// A deterministic linkage index populated from installed package metadata.
#[derive(Debug, Clone, Default)]
pub struct InstalledDynlibIndex {
    default_runpaths: BTreeSet<String>,
    objects: BTreeMap<String, InstalledObject>,
    providers: BTreeMap<SonameAtom, BTreeSet<String>>,
    consumers: BTreeMap<SonameAtom, BTreeSet<String>>,
}

#[derive(Debug, Clone)]
struct InstalledObject {
    owner: Option<String>,
    soname: Option<SonameAtom>,
    runpaths: BTreeSet<String>,
    needed: BTreeSet<SonameAtom>,
}

impl InstalledDynlibIndex {
    pub fn new<S: AsRef<str>>(default_runpaths: &[S]) -> Self {
        Self {
            default_runpaths: default_runpaths
                .iter()
                .map(|path| normalize_path(path.as_ref()))
                .collect(),
            ..Self::default()
        }
    }

    /// Adds or replaces one object. Missing categories use Portage's legacy
    /// architecture-to-category approximation.
    pub fn add(&mut self, owner: Option<&str>, entry: NeededElfEntry) -> Result<(), DynlibError> {
        let category = entry
            .multilib_category
            .as_deref()
            .unwrap_or_else(|| approximate_abi_category(&entry.arch));
        if category.is_empty() {
            return Err(DynlibError::MissingAbiCategory {
                filename: entry.filename,
            });
        }

        let path = normalize_path(&entry.filename);
        let object = InstalledObject {
            owner: owner.map(str::to_string),
            soname: entry
                .soname
                .as_ref()
                .map(|soname| SonameAtom::new(category, soname)),
            runpaths: expanded_runpaths(&entry, &path),
            needed: entry
                .needed
                .iter()
                .map(|soname| SonameAtom::new(category, soname))
                .collect(),
        };

        if let Some(previous) = self.objects.remove(&path) {
            remove_index_path(&mut self.providers, previous.soname.as_ref(), &path);
            for needed in &previous.needed {
                remove_index_path(&mut self.consumers, Some(needed), &path);
            }
        }
        if let Some(soname) = &object.soname {
            self.providers
                .entry(soname.clone())
                .or_default()
                .insert(path.clone());
        }
        for needed in &object.needed {
            self.consumers
                .entry(needed.clone())
                .or_default()
                .insert(path.clone());
        }
        self.objects.insert(path, object);
        Ok(())
    }

    pub fn owner_of(&self, path: &str) -> Result<Option<&str>, DynlibError> {
        Ok(self.object(path)?.owner.as_deref())
    }

    pub fn soname_of(&self, path: &str) -> Result<Option<&SonameAtom>, DynlibError> {
        Ok(self.object(path)?.soname.as_ref())
    }

    pub fn library_objects(&self) -> Vec<&str> {
        self.objects
            .iter()
            .filter_map(|(path, object)| object.soname.as_ref().map(|_| path.as_str()))
            .collect()
    }

    /// Returns every visible provider for each SONAME required by `consumer`.
    /// Missing SONAMEs are retained with an empty provider set.
    pub fn providers_for(
        &self,
        consumer: &str,
    ) -> Result<BTreeMap<SonameAtom, BTreeSet<String>>, DynlibError> {
        let consumer = self.object(consumer)?;
        Ok(consumer
            .needed
            .iter()
            .map(|needed| {
                let providers = self
                    .providers
                    .get(needed)
                    .into_iter()
                    .flatten()
                    .filter(|path| self.provider_visible(path, consumer))
                    .cloned()
                    .collect();
                (needed.clone(), providers)
            })
            .collect())
    }

    /// Returns consumers that can resolve the provider through a default path,
    /// explicit RUNPATH, or an implicit same-package path.
    pub fn consumers_of(&self, provider: &str) -> Result<BTreeSet<String>, DynlibError> {
        let provider_path = normalize_path(provider);
        let provider_object = self.object(&provider_path)?;
        let Some(soname) = &provider_object.soname else {
            return Ok(BTreeSet::new());
        };
        Ok(self
            .consumers
            .get(soname)
            .into_iter()
            .flatten()
            .filter(|path| {
                self.objects
                    .get(*path)
                    .is_some_and(|consumer| self.provider_visible(&provider_path, consumer))
            })
            .cloned()
            .collect())
    }

    /// Returns consumers that would lose this SONAME if `provider` and all
    /// objects owned by `removed_owners` disappeared.
    pub fn consumers_requiring(
        &self,
        provider: &str,
        removed_owners: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, DynlibError> {
        let provider_path = normalize_path(provider);
        let provider_object = self.object(&provider_path)?;
        let Some(soname) = &provider_object.soname else {
            return Ok(BTreeSet::new());
        };

        Ok(self
            .consumers_of(&provider_path)?
            .into_iter()
            .filter(|consumer_path| {
                let consumer = &self.objects[consumer_path];
                !self.providers.get(soname).is_some_and(|providers| {
                    providers.iter().any(|candidate| {
                        candidate != &provider_path
                            && self.objects[candidate]
                                .owner
                                .as_ref()
                                .is_none_or(|owner| !removed_owners.contains(owner))
                            && self.provider_visible(candidate, consumer)
                    })
                })
            })
            .collect())
    }

    /// Lists indexed consumers with no visible provider for one or more needs.
    pub fn broken_consumers(&self) -> BTreeMap<String, BTreeSet<SonameAtom>> {
        self.objects
            .iter()
            .filter_map(|(path, object)| {
                let missing: BTreeSet<_> = object
                    .needed
                    .iter()
                    .filter(|needed| {
                        !self.providers.get(*needed).is_some_and(|providers| {
                            providers
                                .iter()
                                .any(|provider| self.provider_visible(provider, object))
                        })
                    })
                    .cloned()
                    .collect();
                (!missing.is_empty()).then(|| (path.clone(), missing))
            })
            .collect()
    }

    fn object(&self, path: &str) -> Result<&InstalledObject, DynlibError> {
        let path = normalize_path(path);
        self.objects
            .get(&path)
            .ok_or(DynlibError::UnknownObject { path })
    }

    fn provider_visible(&self, provider_path: &str, consumer: &InstalledObject) -> bool {
        let provider = &self.objects[provider_path];
        if provider.owner.is_some() && provider.owner == consumer.owner {
            return true;
        }
        let provider_dir = dirname(provider_path);
        consumer.runpaths.contains(&provider_dir) || self.default_runpaths.contains(&provider_dir)
    }
}

/// Returns whether `directory` contains a regular `*.so` file, following only
/// symlink targets represented inside `directory`.
pub fn installed_dynlibs(directory: impl AsRef<Path>) -> io::Result<bool> {
    let root = fs::canonicalize(directory)?;
    let mut directories = vec![root.clone()];

    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                directories.push(entry.path());
            } else if entry.file_name().as_encoded_bytes().ends_with(b".so")
                && symlink_target_is_regular(&root, &entry.path())?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn symlink_target_is_regular(root: &Path, path: &Path) -> io::Result<bool> {
    let mut target = path.to_path_buf();
    for _ in 0..MAX_SYMLINKS {
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if metadata.is_file() {
            return match fs::canonicalize(&target) {
                Ok(target) => Ok(target.starts_with(root)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            };
        }
        if !metadata.file_type().is_symlink() {
            return Ok(false);
        }

        let link = fs::read_link(&target)?;
        let candidate = if link.is_absolute() {
            lexical_normalize(&link)
        } else {
            lexical_normalize(&target.parent().unwrap_or(root).join(link))
        };
        target = if candidate.starts_with(root) {
            candidate
        } else {
            lexical_normalize(&root.join(candidate.strip_prefix("/").unwrap_or(&candidate)))
        };
    }
    Ok(false)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let absolute = path.is_absolute();
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !absolute {
                    normalized.push("..");
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn expanded_runpaths(entry: &NeededElfEntry, filename: &str) -> BTreeSet<String> {
    let origin = dirname(filename);
    entry
        .runpaths
        .iter()
        .map(|runpath| {
            normalize_path(
                &runpath
                    .replace("${ORIGIN}", &origin)
                    .replace("$ORIGIN", &origin),
            )
        })
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn dirname(path: &str) -> String {
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
        None => ".".to_string(),
    }
}

fn approximate_abi_category(arch: &str) -> &str {
    match arch {
        "386" => "x86_32",
        "68K" => "m68k_32",
        "AARCH64" => "arm_64",
        "ALPHA" => "alpha_64",
        "ARM" => "arm_32",
        "IA_64" => "ia64_64",
        "MIPS" => "mips_o32",
        "PARISC" => "hppa_64",
        "PPC" => "ppc_32",
        "PPC64" => "ppc_64",
        "S390" => "s390_64",
        "SH" => "sh_32",
        "SPARC" | "SPARC32PLUS" => "sparc_32",
        "SPARCV9" => "sparc_64",
        "X86_64" => "x86_64",
        other => other,
    }
}

fn flatten_atoms(values: BTreeMap<String, BTreeSet<String>>) -> BTreeSet<SonameAtom> {
    values
        .into_iter()
        .flat_map(|(category, sonames)| {
            sonames
                .into_iter()
                .map(move |soname| SonameAtom::new(category.clone(), soname))
        })
        .collect()
}

fn format_metadata(atoms: &BTreeSet<SonameAtom>) -> Option<String> {
    let mut output = String::new();
    let mut category = None;
    for atom in atoms {
        if category != Some(atom.multilib_category.as_str()) {
            if !output.is_empty() {
                output.push(' ');
            }
            output.push_str(&atom.multilib_category);
            output.push(':');
            category = Some(&atom.multilib_category);
        }
        output.push(' ');
        output.push_str(&atom.soname);
    }
    if output.is_empty() {
        None
    } else {
        output.push('\n');
        Some(output)
    }
}

fn remove_index_path(
    index: &mut BTreeMap<SonameAtom, BTreeSet<String>>,
    atom: Option<&SonameAtom>,
    path: &str,
) {
    let Some(atom) = atom else {
        return;
    };
    let remove_atom = index.get_mut(atom).is_some_and(|paths| {
        paths.remove(path);
        paths.is_empty()
    });
    if remove_atom {
        index.remove(atom);
    }
}

#[derive(Debug, Clone, Default)]
struct GlobSet(Vec<Vec<GlobToken>>);

impl GlobSet {
    fn parse(value: &str) -> Result<Self, DynlibError> {
        if value.len() > MAX_EXCLUDE_BYTES {
            return Err(DynlibError::InvalidExcludes(format!(
                "value is {} bytes; maximum is {MAX_EXCLUDE_BYTES}",
                value.len()
            )));
        }
        let patterns = shell_words::split(value)
            .map_err(|error| DynlibError::InvalidExcludes(error.to_string()))?;
        if patterns.len() > MAX_EXCLUDE_PATTERNS {
            return Err(DynlibError::InvalidExcludes(format!(
                "contains {} patterns; maximum is {MAX_EXCLUDE_PATTERNS}",
                patterns.len()
            )));
        }
        Ok(Self(
            patterns
                .into_iter()
                .map(|pattern| compile_glob(pattern.trim_start_matches('/')))
                .collect(),
        ))
    }

    fn matches(&self, value: &str) -> bool {
        self.0.iter().any(|pattern| glob_matches(pattern, value))
    }
}

#[derive(Debug, Clone)]
enum GlobToken {
    AnySequence,
    AnyChar,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl GlobToken {
    fn matches(&self, value: char) -> bool {
        match self {
            Self::AnySequence => true,
            Self::AnyChar => true,
            Self::Literal(expected) => *expected == value,
            Self::Class { negated, ranges } => {
                ranges
                    .iter()
                    .any(|(start, end)| *start <= value && value <= *end)
                    != *negated
            }
        }
    }
}

fn compile_glob(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                if !matches!(tokens.last(), Some(GlobToken::AnySequence)) {
                    tokens.push(GlobToken::AnySequence);
                }
                index += 1;
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                index += 1;
            }
            '[' => {
                let mut end = index + 1;
                if chars
                    .get(end)
                    .is_some_and(|value| *value == '!' || *value == '^')
                {
                    end += 1;
                }
                if chars.get(end) == Some(&']') {
                    end += 1;
                }
                while end < chars.len() && chars[end] != ']' {
                    end += 1;
                }
                if end == chars.len() {
                    tokens.push(GlobToken::Literal('['));
                    index += 1;
                    continue;
                }

                let mut start = index + 1;
                let negated = chars
                    .get(start)
                    .is_some_and(|value| *value == '!' || *value == '^');
                if negated {
                    start += 1;
                }
                let mut ranges = Vec::new();
                while start < end {
                    if start + 2 < end && chars[start + 1] == '-' {
                        ranges.push((chars[start], chars[start + 2]));
                        start += 3;
                    } else {
                        ranges.push((chars[start], chars[start]));
                        start += 1;
                    }
                }
                tokens.push(GlobToken::Class { negated, ranges });
                index = end + 1;
            }
            literal => {
                tokens.push(GlobToken::Literal(literal));
                index += 1;
            }
        }
    }
    tokens
}

fn glob_matches(pattern: &[GlobToken], value: &str) -> bool {
    let value: Vec<char> = value.chars().collect();
    let mut state = vec![false; value.len() + 1];
    state[0] = true;

    for token in pattern {
        let mut next = vec![false; value.len() + 1];
        if matches!(token, GlobToken::AnySequence) {
            next[0] = state[0];
            for index in 1..=value.len() {
                next[index] = state[index] || next[index - 1];
            }
        } else {
            for index in 0..value.len() {
                if state[index] && token.matches(value[index]) {
                    next[index + 1] = true;
                }
            }
        }
        state = next;
    }
    state[value.len()]
}
