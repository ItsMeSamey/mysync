mod common;

use serde_json::{json, Value};

#[test]
fn hyperbee_public_surfaces_match_pinned_reference() -> common::Result<()> {
    let output = common::js::run_oracle_script("surface.cjs")?;
    let actual: Value = serde_json::from_slice(&output.stdout)?;
    let view = json!({
        "methods": ["batch","checkout","clearUnlinked","createDiffStream","createHistoryStream","createRangeIterator","createReadStream","del","get","getAndWatch","getBySeq","getHeader","peek","put","replicate","snapshot","sub","update","watch"],
        "getters": ["discoveryKey","id","key","readable","version","writable"],
        "properties": ["alwaysDuplicate","closed","closing","core","extension","feed","keyEncoding","metadata","opened","opening","prefix","readonly","sep","valueEncoding"]
    });
    let expected = json!({
        "hyperbee": view.clone(),
        "hyperbeeStatic": ["isHyperbee"],
        "batch": {
            "methods": ["close","createRangeIterator","createReadStream","del","destroy","flush","get","getBlock","getBySeq","getKey","getRoot","links","lock","peek","put","ready","toBlocks"],
            "getters": ["version"],
            "properties": ["appending","autoFlush","blocks","checkout","core","encoding","feed","index","isSnapshot","length","locked","maxBlocksCached","options","root","rootSeq","shouldUpdate","tree","updating"]
        },
        "sub": view
    });
    assert_eq!(
        actual, expected,
        "published Hyperbee surface changed; classify and cover the delta before updating the pin"
    );
    Ok(())
}
