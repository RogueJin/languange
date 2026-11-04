mod auth;
mod bilibili;
mod book;
mod config;
mod cut;
mod daily;
mod drill;
mod enrich;
mod furigana;
mod omlx;
mod practice;
mod score;
mod users;
mod segment;
mod serve;
mod transcribe;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "news-drill",
    version,
    about = "Download English news videos from bilibili and turn them into listening/speaking practices"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Download the audio track of a bilibili video
    Download {
        /// bilibili video URL or BV id
        input: String,
    },
    /// Transcribe the downloaded audio into a timestamped transcript
    Transcribe {
        /// BV id of a downloaded video
        bvid: String,
        /// Try bilibili CC subtitles first, fall back to local whisper
        #[arg(long)]
        prefer_cc: bool,
        /// Re-run even if the output already exists
        #[arg(long)]
        force: bool,
    },
    /// Split the transcript into topics with summaries (via omlx LLM)
    Segment {
        /// BV id of a transcribed video
        bvid: String,
        /// Force an exact number of topics (0 = let the model decide)
        #[arg(long, default_value_t = 0)]
        topics: usize,
        /// Re-run even if the output already exists
        #[arg(long)]
        force: bool,
    },
    /// Cut the audio into one clip per topic (with per-clip srt subtitles)
    Cut {
        /// BV id of a segmented video
        bvid: String,
        /// Re-run even if the clips already exist
        #[arg(long)]
        force: bool,
    },
    /// Generate practice materials into learning_guide/english/news-practice
    Practice {
        /// BV id of a segmented video
        bvid: String,
    },
    /// Serve practice pages over the LAN (open on iPhone Safari)
    Serve {
        /// Port to listen on
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },
    /// Fetch the uploader's latest BBC videos and turn them into practices
    Daily,
    /// Install a launchd job that runs `news-drill daily` every day
    Schedule {
        /// Time of day, HH:MM (default 07:30)
        #[arg(long, default_value = "07:30")]
        time: String,
    },
    /// Book shadowing: import a book and generate read-along audio
    Book {
        #[command(subcommand)]
        command: BookCommands,
    },
    /// Run the whole pipeline: download -> transcribe -> segment -> cut -> practice
    Run {
        /// bilibili video URL or BV id
        input: String,
        /// Try bilibili CC subtitles first, fall back to local whisper
        #[arg(long)]
        prefer_cc: bool,
        /// Force an exact number of topics (0 = let the model decide)
        #[arg(long, default_value_t = 0)]
        topics: usize,
        /// Re-run every stage even if outputs already exist
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BookCommands {
    /// Import a txt/md/epub book and split it into shadowing chunks
    Import {
        /// Path to the book file (.txt/.md/.epub)
        file: String,
        /// Override the book title
        #[arg(long)]
        title: Option<String>,
    },
    /// Generate TTS audio for book chunks (default: chapter 1 only)
    Tts {
        /// Book slug (shown by `book import`)
        slug: String,
        /// Generate only this chapter (1-based)
        #[arg(long)]
        chapter: Option<usize>,
        /// Generate all chapters
        #[arg(long)]
        all: bool,
    },
    /// Generate per-chapter practice (vocab / grammar / story retell)
    Enrich {
        /// Book slug (shown by `book import`)
        slug: String,
        /// Regenerate even if enrich.json exists
        #[arg(long)]
        force: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let (cfg, _root) = config::Config::load()?;
    match cli.command {
        Commands::Download { input } => {
            bilibili::download(&cfg, &input)?;
        }
        Commands::Transcribe { bvid, prefer_cc, force } => {
            transcribe::run(&cfg, &bvid, prefer_cc, force)?
        }
        Commands::Segment { bvid, topics, force } => segment::run(&cfg, &bvid, topics, force)?,
        Commands::Cut { bvid, force } => cut::run(&cfg, &bvid, force)?,
        Commands::Practice { bvid } => practice::run(&cfg, &bvid, false)?,
        Commands::Serve { port } => serve::run(&cfg, port)?,
        Commands::Daily => daily::run(&cfg)?,
        Commands::Schedule { time } => daily::schedule_install(&cfg, &time)?,
        Commands::Book { command } => match command {
            BookCommands::Import { file, title } => {
                book::import(&cfg, std::path::Path::new(&file), title.as_deref())?;
            }
            BookCommands::Tts {
                slug,
                chapter,
                all,
            } => book::tts(&cfg, &slug, chapter, all)?,
            BookCommands::Enrich { slug, force } => book::enrich(&cfg, &slug, force)?,
        },
        Commands::Run {
            input,
            prefer_cc,
            topics,
            force,
        } => {
            let bvid = bilibili::download(&cfg, &input)?;
            transcribe::run(&cfg, &bvid, prefer_cc, force)?;
            segment::run(&cfg, &bvid, topics, force)?;
            cut::run(&cfg, &bvid, force)?;
            practice::run(&cfg, &bvid, force)?;
        }
    }
    Ok(())
}
