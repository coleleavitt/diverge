//! Complete behavioral port of Portage's GLSA security-set test.
//!
//! Reference:
//! `research/portage/lib/portage/tests/glsa/test_security_set.py`

use std::fs;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::sets::{
    GlsaAdvisory,
    GlsaError,
    GlsaRange,
    GlsaRangeKind,
    MAX_GLSA_XML_BYTES,
    SecuritySet,
};

#[test]
fn security_set_selects_only_installed_vulnerable_packages_with_an_upgrade() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("metadata/glsa");
    fs::create_dir_all(&directory).unwrap();
    write_glsa(
        &directory,
        "201301-01",
        &glsa_xml(
            "201301-01",
            "cat/A-vulnerable",
            "*",
            "lt",
            "2.2",
            "ge",
            "2.2",
        ),
    );
    write_glsa(
        &directory,
        "201301-02",
        &glsa_xml(
            "201301-02",
            "cat/B-not-vulnerable",
            "*",
            "lt",
            "4.4",
            "ge",
            "4.4",
        ),
    );
    write_glsa(
        &directory,
        "201301-03",
        &glsa_xml(
            "201301-03",
            "cat/NotInstalled",
            "*",
            "lt",
            "3.5",
            "ge",
            "3.5",
        ),
    );
    let available = db(&[
        ("cat/A-vulnerable-2.2", "0"),
        ("cat/B-not-vulnerable-4.5", "0"),
    ]);
    let installed = db(&[
        ("cat/A-vulnerable-2.1", "0"),
        ("cat/B-not-vulnerable-4.4", "0"),
    ]);

    let security = SecuritySet::from_directory(&directory).unwrap();
    let updates = security
        .select_updates("x86", &available, &installed)
        .unwrap();

    assert_eq!(security.advisories().len(), 3);
    assert_eq!(
        updates.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["=cat/A-vulnerable-2.2"]
    );
}

#[test]
fn malformed_architectures_and_ranges_fail_before_selection() {
    for (arch, range) in [
        ("amd64,sparc", "lt"),
        ("~amd64", "lt"),
        ("amd64 sparc $$$$", "lt"),
        ("*", "None"),
    ] {
        let error = GlsaAdvisory::parse(&glsa_xml(
            "201301-04",
            "cat/A-vulnerable",
            arch,
            range,
            "2.2",
            "ge",
            "2.2",
        ))
        .unwrap_err();
        assert!(
            matches!(error, GlsaError::Format(_)),
            "{arch} {range}: {error}"
        );
    }
}

#[test]
fn glsa_ranges_match_portage_versions_and_revision_only_operators() {
    use GlsaRangeKind::{
        Equal,
        GreaterOrEqual,
        GreaterThan,
        LessOrEqual,
        LessThan,
        RevisionGreaterOrEqual,
        RevisionGreaterThan,
        RevisionLessOrEqual,
        RevisionLessThan,
    };
    let cases = [
        (LessThan, "2", "1.9", true),
        (LessOrEqual, "2", "2", true),
        (Equal, "2-r0", "2", true),
        (GreaterThan, "2", "2.1", true),
        (GreaterOrEqual, "2", "1.9", false),
        (RevisionLessThan, "2-r2", "2-r1", true),
        (RevisionLessOrEqual, "2-r2", "2-r2", true),
        (RevisionGreaterThan, "2-r2", "2-r3", true),
        (RevisionGreaterOrEqual, "2-r2", "2-r1", false),
        (RevisionGreaterOrEqual, "2-r2", "2.1-r9", false),
    ];
    for (kind, wanted, candidate, expected) in cases {
        let range = GlsaRange {
            kind,
            version: wanted.to_string(),
            slot: None,
        };
        assert_eq!(range.matches_version(candidate), expected, "{kind:?}");
    }
}

#[test]
fn security_set_honors_arch_slots_and_deduplicates_to_highest_update() {
    let matching = GlsaAdvisory::parse(&glsa_xml(
        "201301-10",
        "cat/A",
        "amd64 sparc",
        "lt",
        "2",
        "ge",
        "2",
    ))
    .unwrap();
    let higher = GlsaAdvisory::parse(&glsa_xml(
        "201301-11",
        "cat/A",
        "amd64",
        "lt",
        "3",
        "ge",
        "3",
    ))
    .unwrap();
    let wrong_arch =
        GlsaAdvisory::parse(&glsa_xml("201301-12", "cat/B", "x86", "lt", "2", "ge", "2")).unwrap();
    let available = db(&[("cat/A-2", "0"), ("cat/A-3", "0"), ("cat/B-2", "0")]);
    let installed = db(&[("cat/A-1", "0"), ("cat/B-1", "0")]);
    assert_eq!(
        SecuritySet::new(vec![matching.clone()])
            .select_updates_with_mode("amd64", &available, &installed, false)
            .unwrap()[0]
            .to_string(),
        "=cat/A-3"
    );
    let security = SecuritySet::new(vec![matching, higher, wrong_arch]);

    let updates = security
        .select_updates("amd64", &available, &installed)
        .unwrap();
    assert_eq!(updates[0].to_string(), "=cat/A-3");
    assert_eq!(updates.len(), 1);

    let slotted = GlsaAdvisory::parse(&glsa_xml_with_slots(
        "201301-13",
        "cat/C",
        "*",
        ("lt", "2", "1"),
        ("ge", "2", "1"),
    ))
    .unwrap();
    let security = SecuritySet::new(vec![slotted]);
    assert!(
        security
            .select_updates("amd64", &db(&[("cat/C-2", "2")]), &db(&[("cat/C-1", "1")]),)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        security
            .select_updates("amd64", &db(&[("cat/C-2", "1")]), &db(&[("cat/C-1", "1")]),)
            .unwrap()[0]
            .to_string(),
        "=cat/C-2"
    );
}

#[test]
fn glsa_parser_is_bounded_and_rejects_entity_definitions() {
    let oversized = " ".repeat(MAX_GLSA_XML_BYTES + 1);
    assert!(matches!(
        GlsaAdvisory::parse(&oversized),
        Err(GlsaError::Limit(_))
    ));

    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("metadata/glsa");
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("glsa-201301-19.xml"),
        vec![b' '; MAX_GLSA_XML_BYTES + 1],
    )
    .unwrap();
    assert!(matches!(
        SecuritySet::from_directory(&directory),
        Err(GlsaError::Limit(_))
    ));

    let entity = glsa_xml("201301-20", "cat/A", "*", "lt", "2", "ge", "2").replace(
        "<!DOCTYPE glsa SYSTEM \"http://www.gentoo.org/dtd/glsa.dtd\">",
        "<!DOCTYPE glsa [<!ENTITY x SYSTEM \"file:///etc/passwd\">]>",
    );
    assert!(matches!(
        GlsaAdvisory::parse(&entity),
        Err(GlsaError::Format(_))
    ));

    let unknown_reference = glsa_xml("201301-21", "cat/A", "*", "lt", "2", "ge", "2")
        .replace("Upgrade &gt; now.", "Upgrade &unknown; now.");
    assert!(matches!(
        GlsaAdvisory::parse(&unknown_reference),
        Err(GlsaError::Format(_))
    ));

    let invalid_slot = glsa_xml_with_slots(
        "201301-22",
        "cat/A",
        "*",
        ("rge", "2-r1", "bad slot"),
        ("ge", "2", "*"),
    );
    assert!(matches!(
        GlsaAdvisory::parse(&invalid_slot),
        Err(GlsaError::Format(_))
    ));
}

#[test]
fn directory_loader_rejects_filename_id_mismatch_and_symlinked_glsa() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("metadata/glsa");
    fs::create_dir_all(&directory).unwrap();
    write_glsa(
        &directory,
        "201301-30",
        &glsa_xml("201301-31", "cat/A", "*", "lt", "2", "ge", "2"),
    );
    assert!(matches!(
        SecuritySet::from_directory(&directory),
        Err(GlsaError::Format(_))
    ));

    fs::remove_file(directory.join("glsa-201301-30.xml")).unwrap();
    let outside = temp.path().join("outside.xml");
    fs::write(
        &outside,
        glsa_xml("201301-32", "cat/A", "*", "lt", "2", "ge", "2"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, directory.join("glsa-201301-32.xml")).unwrap();
    assert!(matches!(
        SecuritySet::from_directory(&directory),
        Err(GlsaError::Format(_))
    ));
}

fn db(packages: &[(&str, &str)]) -> PackageDb {
    let mut db = PackageDb::new();
    for (cpv, slot) in packages {
        db.insert(
            *cpv,
            PackageMetadata {
                slot: Some((*slot).to_string()),
                ..PackageMetadata::default()
            },
        );
    }
    db
}

fn write_glsa(directory: &std::path::Path, id: &str, xml: &str) {
    fs::write(directory.join(format!("glsa-{id}.xml")), xml).unwrap();
}

fn glsa_xml(
    id: &str,
    package: &str,
    arch: &str,
    vulnerable_range: &str,
    vulnerable_version: &str,
    unaffected_range: &str,
    unaffected_version: &str,
) -> String {
    glsa_xml_with_slots(
        id,
        package,
        arch,
        (vulnerable_range, vulnerable_version, "*"),
        (unaffected_range, unaffected_version, "*"),
    )
}

fn glsa_xml_with_slots(
    id: &str,
    package: &str,
    arch: &str,
    vulnerable: (&str, &str, &str),
    unaffected: (&str, &str, &str),
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE glsa SYSTEM "http://www.gentoo.org/dtd/glsa.dtd">
<glsa id="{id}">
  <title>Security test</title>
  <synopsis>Security test</synopsis>
  <product type="ebuild">Gentoo</product>
  <announced>January 18, 2013</announced>
  <revised count="1">January 18, 2013</revised>
  <affected>
    <package name="{package}" auto="yes" arch="{arch}">
      <unaffected range="{}" slot="{}">{}</unaffected>
      <vulnerable range="{}" slot="{}">{}</vulnerable>
    </package>
  </affected>
  <description><p>Security test.</p></description>
  <impact type="normal"><p>Security test.</p></impact>
  <workaround><p>None.</p></workaround>
  <resolution><p>Upgrade &gt; now.</p></resolution>
  <references></references>
</glsa>
"#,
        unaffected.0, unaffected.2, unaffected.1, vulnerable.0, vulnerable.2, vulnerable.1,
    )
}
