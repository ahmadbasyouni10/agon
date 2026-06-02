use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    let model = "qwen2.5:7b";
    let prompt = "In one sentence, what is a git worktree?";

    println!("> asking {model}: {prompt}\n");
    let reply = agon_core::chat_once(model, prompt).await?;
    println!("{reply}");

    Ok(())
}
