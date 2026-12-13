//! Identical ordinary-listener process for the baseline and candidate builds.
use std::io::{BufRead, Write};

use mikrio::{CreateBucketInput, ListenOptions, OpenOptions, Store};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open(OpenOptions::new("store")).await?;

    store
        .create_bucket(CreateBucketInput::builder("photos").build()?)
        .await?;

    let server = store.listen(ListenOptions::default()).await?;

    {
        let mut output = std::io::stdout().lock();
        writeln!(output, "{}", server.endpoint())?;
        writeln!(output, "{}", server.credentials().access_key_id())?;
        writeln!(output, "{}", server.credentials().secret_access_key())?;
        output.flush()?;
    }

    tokio::task::spawn_blocking(|| std::io::stdin().lock().lines().next()).await?;
    server.close().await?;
    store.close().await?;
    Ok(())
}
