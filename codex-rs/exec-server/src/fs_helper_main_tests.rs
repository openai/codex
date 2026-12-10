#![cfg(test)]

use super::*;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsReadFileResponse;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn helper_serves_framed_reads_and_a_final_eof_request() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut input = Vec::new();
    for name in ["first", "second"] {
        let file = directory.path().join(name);
        std::fs::write(&file, name)?;
        if !input.is_empty() {
            input.push(b'\n');
        }
        serde_json::to_writer(
            &mut input,
            &FsHelperRequest::ReadFile(FsReadFileParams {
                path: PathUri::from_host_native_path(file)?,
                follow_symlinks: None,
                sandbox: None,
            }),
        )?;
    }
    let mut output = Vec::new();
    serve(input.as_slice(), &mut output)
        .await
        .map_err(anyhow::Error::from_boxed)?;
    let responses = std::str::from_utf8(&output)?
        .lines()
        .map(serde_json::from_str::<FsHelperResponse>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        responses,
        ["Zmlyc3Q=", "c2Vjb25k"].map(|data| FsHelperResponse::Ok(FsHelperPayload::ReadFile(
            FsReadFileResponse {
                data_base64: data.into()
            }
        )))
    );
    Ok(())
}
