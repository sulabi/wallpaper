use clap::{Args, Parser, Subcommand};
use configfs::ConfigFile;
use std::{cell::OnceCell, process::ExitCode};
use wallpaper::{
    Connection, Save, SearchMode, SearchParams, Source, Wallpaper, WallpaperApi, WallpaperConfig,
    WallpaperImage, WallpaperSetter, api,
    config::WallpaperPath,
    db,
    source::{AsWallpaperPath, Fetch, LocalSource},
};

#[derive(Parser)]
#[command(
    name = "wallpaper",
    version,
    about = "Search, download, and set wallpapers"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List matching wallpapers without downloading or setting them
    Search(SearchArgs),
    /// Set the first matching wallpaper and save web downloads to the library
    Set(SetArgs),

    /// Download matching Wallhaven wallpapers into the local library
    Populate {
        /// Search terms; omit to request random wallpapers
        query: Option<String>,
        /// Maximum number to download from the returned search results
        #[arg(short, long, default_value = "10", value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
    },
}

#[derive(Args)]
struct SetArgs {
    /// wallpaper search query; omit for random wallpapers
    query: Option<String>,
    /// search from wallhaven or from downloaded wallpapers
    #[arg(short, long, value_enum, default_value_t = default_source())]
    source: Source,

    /// picks a random wallpaper
    #[arg(short, long, default_value_t = false)]
    random: bool,

    // sets a wallpaper from the configured path
    #[arg(long, conflicts_with_all = ["random", "source", "query"], default_value_t = false)]
    from_config: bool,
}

#[derive(Args)]
struct SearchArgs {
    /// wallpaper search query; omit for random wallpapers
    query: Option<String>,
    /// search from wallhaven or from downloaded wallpapers
    #[arg(short, long, value_enum, default_value_t = default_source())]
    source: Source,

    /// picks a random wallpaper
    #[arg(short, long, default_value_t = false)]
    random: bool,
}

fn default_source() -> Source {
    WallpaperConfig::get().default_source
}

fn search_mode(query: Option<&str>) -> SearchMode {
    match query {
        Some(query) => SearchMode::Query(query.to_owned()),
        None => SearchMode::Random,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Err(e) = WallpaperConfig::init_or_default() {
        eprintln!("Failed to init config: {e}");

        return ExitCode::FAILURE;
    }

    let cli = Cli::parse();
    let time = std::time::Instant::now();

    match run(cli).await {
        Ok(()) => {
            println!("took {}ms", time.elapsed().as_millis());

            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), wallpaper::Error> {
    let connection = OnceCell::new();
    let lazy_db = || -> Result<&Connection, wallpaper::Error> {
        if connection.get().is_none() {
            let _ = connection.set(wallpaper::init_db()?);
        }

        Ok(connection.get().expect("connected"))
    };

    wallpaper::init_conf()?;

    match cli.command {
        Command::Search(args) => match args.source {
            Source::Web => search(api::Wallhaven, args.query, lazy_db()?, false, false).await,
            Source::Local => {
                let connection = lazy_db()?;

                search(
                    api::Local::new(connection),
                    args.query,
                    connection,
                    false,
                    false,
                )
                .await
            }
        },
        Command::Set(args) => match args.source {
            Source::Web if !args.from_config => {
                search(api::Wallhaven, args.query, lazy_db()?, true, true).await
            }

            Source::Local => {
                println!("setting local");

                let configured_wall = args
                    .from_config
                    .then(|| {
                        let config = WallpaperConfig::get();
                        println!("from config!");

                        match config.wallpaper.as_ref() {
                            Some(WallpaperPath::Path(path)) => Some(path.to_path_buf()),
                            _ => None,
                        }
                    })
                    .flatten();

                if let Some(path) = configured_wall {
                    println!("got config wall {}", path.display());
                    let wallpaper = Wallpaper {
                        source: LocalSource { path: path.clone() },
                        image: WallpaperImage::from_path(&path)?,
                        tags: Vec::new(),
                    };

                    wallpaper.set_wallpaper().await.map(|_| ())
                } else {
                    let connection = lazy_db()?;

                    search(
                        api::Local::new(connection),
                        args.query,
                        connection,
                        true,
                        false,
                    )
                    .await
                }
            }

            _ => unreachable!("from_config can't be used with Source::Web"),
        },

        Command::Populate { query, count } => {
            let params = SearchParams::new(search_mode(query.as_deref()), api::Wallhaven);
            let wallpapers = wallpaper::search_wallpapers(params).await?;
            let mut saved = 0;

            for wallpaper in wallpapers.into_iter().take(count as usize) {
                let local = wallpaper.fetch().await?.save().await?;
                println!("Saved {}", local.source.path.display());
                db::add_wallpaper(lazy_db()?, local)?;
                saved += 1;
            }
            println!("Saved {saved} wallpaper(s).");
            Ok(())
        }
    }
}

async fn search<T>(
    api: T,
    query: Option<String>,
    conn: &Connection,
    set: bool,
    register: bool,
) -> Result<(), wallpaper::Error>
where
    T: WallpaperApi,
    Wallpaper<T::Source>: Fetch<Origin = T::Source> + WallpaperSetter,
    T::Source: AsWallpaperPath + Save,
{
    let query = query.as_deref();
    let params = SearchParams::new(search_mode(query), api);
    let wallpapers = wallpaper::search_wallpapers(params).await?;
    if wallpapers.is_empty() {
        println!("No wallpapers found.");
        return Ok(());
    }

    if !set {
        for wallpaper in wallpapers {
            let location = match wallpaper.source.as_wallpaper_path() {
                WallpaperPath::Url(url) => url,
                WallpaperPath::Path(path) => path.display().to_string(),
            };
            let joined_tags = wallpaper
                .tags
                .iter()
                .map(|tag| {
                    if query.is_some_and(|q| tag.to_lowercase().contains(&q.to_lowercase())) {
                        format!("\x1b[38;2;0;255;0m{tag}\x1b[0m")
                    } else {
                        tag.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");

            println!(
                "Name: {}\nTags: {}\nLocation: {}\n",
                wallpaper.image.name, joined_tags, location
            );
        }
        return Ok(());
    }

    if let Some(wallpaper) = wallpapers.into_iter().next() {
        println!("Setting {}", wallpaper.image.name);

        if register {
            let mem = wallpaper.fetch().await?.set_wallpaper().await?;
            let local = mem.save().await?;
            db::add_wallpaper(conn, local)?;
        } else {
            wallpaper.set_wallpaper().await?;
        }
    }
    Ok(())
}
