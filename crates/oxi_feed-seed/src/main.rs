//! Fills an `oxi_feed` database with a large dataset for performance work and
//! UI checks at realistic scale (see the library documentation).
//!
//! Usage: `oxi_feed-seed --database sqlite://data/seed.db?mode=rwc
//! [--users 3] [--feeds 300] [--entries 300] [--seed 7]`
//!
//! Every user signs in with the password `seed-password`; `user1` is an
//! administrator.

use std::time::Instant;

use oxi_feed_seed::{AnyResult, SeedOptions, seed};

fn parse_args() -> AnyResult<(String, SeedOptions)> {
    let mut database = "sqlite://data/seed.db?mode=rwc".to_owned();
    let mut options = SeedOptions::default();
    let mut raw = std::env::args().skip(1);
    while let Some(flag) = raw.next() {
        let value = raw.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--database" => database = value,
            "--users" => options.users = value.parse()?,
            "--feeds" => options.feeds = value.parse()?,
            "--entries" => options.entries = value.parse()?,
            "--seed" => options.seed = value.parse()?,
            other => return Err(format!("unknown flag {other}").into()),
        }
    }
    Ok((database, options))
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    let (database, options) = parse_args()?;
    let started = Instant::now();
    let db = oxi_feed::connect(&database).await?;
    let seeded = seed(&db, &options, |feeds| {
        println!("{feeds} feeds stored ({:.1?})", started.elapsed());
    })
    .await?;
    println!(
        "seeded {} users, {} feeds, {} entries, {} entry states in {:.1?}",
        options.users,
        options.feeds,
        seeded.entries,
        seeded.states,
        started.elapsed()
    );
    Ok(())
}
