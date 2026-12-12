use std::path::PathBuf;

use anyhow::{Context, Result};
use bckt::post::{find_project_root, normalize_tags};
use clap::Parser;

mod bsky;
mod markdown;
mod note;
mod uri;

#[derive(Parser, Debug)]
#[command(
    name = "at2bckt",
    version,
    about = "Import an atproto post into a bckt blog as a note"
)]
struct Cli {
    /// Post to import: a bsky.app URL or an at:// URI
    url: String,
    /// Slug for the new post (defaults to the post's leading words)
    #[arg(long)]
    slug: Option<String>,
    /// Comma-separated tags to add on top of the post's hashtags
    #[arg(long)]
    tags: Option<String>,
    /// Post type stored as `type` in front matter (pass an empty value to omit it)
    #[arg(long = "type", value_name = "TYPE", default_value = "note")]
    post_type: String,
    /// Destination posts directory (defaults to `<project>/posts`)
    #[arg(long)]
    posts_dir: Option<PathBuf>,
    /// Show what would be written without downloading or writing anything
    #[arg(long)]
    dry_run: bool,
    /// Overwrite an earlier import of the same post
    #[arg(long)]
    force: bool,
    /// Alternative AppView host
    #[arg(long, value_name = "URL")]
    appview: Option<String>,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("Error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    let post_ref = uri::parse(&cli.url)?;
    let client = bsky::Client::new(cli.appview.clone());

    let did = client.resolve_authority(&post_ref)?;
    let resolved = uri::PostRef {
        authority: did,
        rkey: post_ref.rkey.clone(),
    };

    let view = client.get_post(&resolved.at_uri())?;

    let posts_root = match cli.posts_dir.clone() {
        Some(dir) => dir,
        None => {
            let cwd = std::env::current_dir().context("failed to determine current directory")?;
            find_project_root(&cwd)
                .context("run this command inside a bckt project (with bckt.yaml)")?
                .join("posts")
        }
    };

    let options = note::Options {
        slug: cli.slug.clone(),
        post_type: cli.post_type.clone(),
        extra_tags: cli.tags.as_deref().map(normalize_tags).unwrap_or_default(),
        posts_root,
        skip_attachments: cli.dry_run,
    };

    let note = note::build(&client, &resolved, &view, &options)?;

    for warning in &note.warnings {
        eprintln!("Warning: {warning}");
    }

    if cli.dry_run {
        println!("Would create {}", note.file.display());
        for attachment in &note.attachments {
            println!("  attachment: {}", attachment.name);
        }
        println!("---8<---");
        print!("{}", note.contents);
        println!("---8<---");
        return Ok(());
    }

    note::write(&note, cli.force)?;

    println!("Imported {} by @{}", note.at_uri, view.author.handle);
    println!("Created {}", note.file.display());
    for attachment in &note.attachments {
        println!("  {} ({} bytes)", attachment.name, attachment.bytes.len());
    }

    Ok(())
}
