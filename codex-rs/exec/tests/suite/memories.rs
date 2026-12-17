//! Verify which memory context reaches the model in fresh headless prompts.

use core_test_support::responses;
use core_test_support::test_codex_exec::test_codex_exec;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_preference_overrides_the_profile_for_one_prompt() -> anyhow::Result<()> {
    let test = test_codex_exec();
    let memories = test.home_path().join("memories");
    std::fs::create_dir_all(&memories)?;
    let summary = "Remember repository preferences for this test.";
    std::fs::write(memories.join("memory_summary.md"), summary)?;
    for (profile, reads) in [("enabled", true), ("disabled", false)] {
        std::fs::write(
            test.home_path().join(format!("{profile}.config.toml")),
            format!(
                "features.memories = true\nmemories.use_memories = {reads}\nmemories.generate_memories = false\n"
            ),
        )?;
    }

    for (profile, flags, included) in [
        ("enabled", vec!["--no-read-memories"], false),
        ("enabled", vec![], true),
        ("enabled", vec!["review", "--no-read-memories"], false),
        ("disabled", vec!["--read-memories"], true),
        ("disabled", vec![], false),
        (
            "disabled",
            vec!["--no-read-memories", "review", "--read-memories"],
            true,
        ),
    ] {
        let prompt = "Count the pages in this book.";
        let server = responses::start_sse_server().await;
        let response = responses::mount_response_handler(&server, |_| {
            responses::sse_response(responses::sse_completed("response"))
        })
        .await;
        test.cmd_with_server(&server)
            .args(["--skip-git-repo-check", "--profile", profile])
            .args(&flags)
            .arg(prompt)
            .assert()
            .success();
        let input = response
            .requests()
            .into_iter()
            .map(|request| request.body_json()["input"].to_string())
            .find(|input| input.contains(prompt))
            .expect("missing prompt request");
        assert_eq!(input.contains(summary), included, "{profile} {flags:?}");
    }
    Ok(())
}
