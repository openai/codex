#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn registered_files_round_trip_without_using_the_readers_platform() {
    let schema = serde_json::to_value(schemars::schema_for!(EnvironmentPathUri)).unwrap();
    assert_eq!(schema["type"], "string");
    for (file, suffix) in [
        ("file:///", "/"),
        ("file:///work/a%23%25", "/work/a%23%25"),
        ("file:///D:/a%20b", "/D:/a%20b"),
        ("file:///C%7C/work", "/C%7C/work"),
        ("file:///C:/work/NUL.txt", "/C:/work/NUL.txt"),
        ("file:///C:/log:notes", "/C:/log:notes"),
        ("file://server/pipe/a", "//server/pipe/a"),
        ("file://server/share/pipe/a", "//server/share/pipe/a"),
        ("file:///work/%FF", "/work/%FF"),
    ] {
        let reference = EnvironmentPathUri::try_from(format!("ENV://BUILD{suffix}")).unwrap();
        assert_eq!(reference.environment_id(), "build");
        assert_eq!(reference.path().to_string(), file);
        let json = serde_json::to_value(&reference).unwrap();
        assert_eq!(json, format!("env://build{suffix}"));
        assert_eq!(
            serde_json::from_value::<EnvironmentPathUri>(json).unwrap(),
            reference
        );
    }
}

#[test]
fn registrations_and_chat_names_are_distinct() {
    let path = PathUri::parse("file:///a").unwrap();
    for id in ["Build", "env731", "env0001", "r", "a/b", "-x", "x.y", ""] {
        assert!(
            EnvironmentPathUri::new(id.into(), path.clone()).is_err(),
            "{id}"
        );
    }
    assert!(EnvironmentPathUri::try_from("env://env731/a".to_owned()).is_err());
}

#[test]
fn reject_ambiguous_or_malformed_references_before_url_normalization() {
    for suffix in [
        "/%2e./x",
        "/a%2Fb",
        "/a%zz",
        "/C|/a",
        "//1/share",
        "//server//file",
        "//server/",
        "/C:/a%5Cb",
        "/file/",
    ] {
        assert!(
            EnvironmentPathUri::try_from(format!("env://build{suffix}")).is_err(),
            "{suffix}"
        );
    }
}

#[test]
fn windows_roots_have_one_spelling() {
    let root = EnvironmentPathUri::try_from("env://build/C:".to_owned()).unwrap();
    let file = PathUri::parse("file:///C:").unwrap();
    assert_eq!(root.to_string(), "env://build/C:/");
    assert_eq!(EnvironmentPathUri::new("build".into(), file).unwrap(), root);
    let share = EnvironmentPathUri::try_from("env://build//server/share".to_owned()).unwrap();
    assert_eq!(share.to_string(), "env://build//server/share/");
}

#[test]
fn equivalent_paths_have_one_file_key() {
    let file = PathUri::parse("file:///work/a%FF").unwrap();
    let key = EnvironmentPathUri::new("build".into(), file).unwrap();
    let link = EnvironmentPathUri::try_from("env://build/work//%61%ff".to_owned()).unwrap();
    assert_eq!(link, key);
    assert_eq!(link.to_string(), "env://build/work/a%FF");

    let path = PathUri::parse("file:///work/100%").unwrap();
    let link = EnvironmentPathUri::new("build".into(), path).unwrap();
    assert_eq!(link.to_string(), "env://build/work/100%25");
}
