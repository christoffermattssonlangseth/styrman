use anyhow::{Context, Result, bail};
use clap::Subcommand;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::ipc::{Request, Response};
use styr_core::mail::{ClientSecret, MailNeed, MailReply, MailRequest};

#[derive(Subcommand)]
pub(crate) enum MailCmd {
    /// Add a mailbox using your own OAuth application.
    Add {
        #[command(subcommand)]
        provider: AddProvider,
    },
    /// List connected mail accounts.
    List,
    /// Remove locally stored credentials for an account.
    Remove { account: String },
    /// Search using Gmail or Outlook query syntax.
    Search {
        query: String,
        #[arg(long)]
        account: Option<String>,
        /// Maximum results, capped at 25.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Read a message by the full ID from search or the brief.
    Read {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum AddProvider {
    /// Sign in with a Google Cloud Desktop app OAuth client.
    Gmail {
        #[arg(long)]
        client_id: String,
        /// Read the OAuth client secret from this file. Prompts without echo when omitted.
        #[arg(long)]
        client_secret_file: Option<PathBuf>,
    },
    /// Sign in with a public Microsoft Entra application.
    Outlook {
        #[arg(long)]
        client_id: String,
        #[arg(long, default_value = "common")]
        tenant: String,
        /// Primary mailbox address. Prompts when omitted.
        #[arg(long)]
        address: Option<String>,
    },
}

pub(super) fn caller() -> Option<String> {
    super::launch_id().or_else(|| {
        // Supply a hint for the daemon's error message if the launch is absent.
        // The socket peer and its process ancestry determine authorization.
        let agent = [
            "STYR_WRAPPER_PID",
            "STYR_LAUNCHED",
            "STYR_NIGHT_ID",
            "CLAUDECODE",
            "CODEX_THREAD_ID",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some());
        let remote_shell = std::env::var("TERM_PROGRAM").as_deref() == Ok("Styrman");
        (agent || remote_shell).then(|| "unattributed".to_owned())
    })
}

pub(crate) fn run(command: MailCmd) -> Result<()> {
    let caller = caller();
    let json = matches!(
        &command,
        MailCmd::Search { json: true, .. } | MailCmd::Read { json: true, .. }
    );
    let request = match command {
        MailCmd::Add { provider } => {
            anyhow::ensure!(
                cfg!(target_os = "macos"),
                "mail setup requires the macOS Keychain"
            );
            match provider {
                AddProvider::Gmail {
                    client_id,
                    client_secret_file,
                } => MailRequest::AddGmail {
                    client_id,
                    client_secret: ClientSecret(client_secret(client_secret_file.as_deref())?),
                },
                AddProvider::Outlook {
                    client_id,
                    tenant,
                    address,
                } => MailRequest::AddOutlook {
                    client_id,
                    tenant,
                    address: address.map_or_else(prompt_address, Ok)?,
                },
            }
        }
        MailCmd::List => MailRequest::List,
        MailCmd::Remove { account } => MailRequest::Remove { account },
        MailCmd::Search {
            query,
            account,
            limit,
            ..
        } => MailRequest::Search {
            query,
            account,
            limit,
        },
        MailCmd::Read { id, .. } => MailRequest::Read { id },
    };
    let mut response = super::call_with_timeout(
        Request::Mail {
            launch_id: caller.clone(),
            request,
        },
        Some(Duration::from_secs(160)),
    )?;
    if let Response::Mail {
        reply: MailReply::Authorize { flow, url, code },
    } = response
    {
        println!("Open {url}");
        if let Some(code) = code {
            println!("Enter the code {code} and sign in to the mailbox you provided.");
        } else {
            println!("Sign in on this Mac to finish connecting Gmail.");
        }
        response = super::call_with_timeout(
            Request::Mail {
                launch_id: caller,
                request: MailRequest::FinishAdd { flow },
            },
            None,
        )?;
    }
    if json {
        let Response::Mail { reply } = response else {
            bail!("unexpected mail reply from styrd")
        };
        println!("{}", serde_json::to_string_pretty(&reply)?);
        return Ok(());
    }
    match response {
        Response::Ok => println!("Mail account removed."),
        Response::Mail {
            reply: MailReply::Added { account },
        } => println!("Connected {}", account.id()),
        Response::Mail {
            reply: MailReply::Accounts { accounts },
        } => {
            for account in accounts {
                println!("{}", account.id());
            }
        }
        Response::Mail {
            reply: MailReply::Search { messages },
        } => {
            for entry in messages {
                print_header(&entry.message);
                println!("{}\n", entry.snippet);
            }
        }
        Response::Mail {
            reply: MailReply::Read { message },
        } => {
            print_header(&message.message);
            println!("{}", message.body);
            if !message.attachments.is_empty() {
                println!("\nAttachments");
                for name in message.attachments {
                    println!("{name}");
                }
            }
        }
        _ => bail!("unexpected mail reply from styrd"),
    }
    Ok(())
}

fn client_secret(file: Option<&Path>) -> Result<String> {
    let secret = if let Some(file) = file {
        let mut secret = String::new();
        std::fs::File::open(file)
            .context("opening Gmail client secret file")?
            .take(4097)
            .read_to_string(&mut secret)
            .context("reading Gmail client secret file")?;
        secret
    } else {
        prompt_secret()?
    };
    anyhow::ensure!(
        secret.len() <= 4096 && !secret.trim().is_empty(),
        "invalid Gmail client secret"
    );
    Ok(secret.trim().to_owned())
}

#[cfg(target_os = "macos")]
fn prompt_secret() -> Result<String> {
    // The system routine reads from the tty with echo disabled and restores the
    // mode on signals. RPP_REQUIRE_TTY prevents fallback to echoed input.
    unsafe extern "C" {
        fn readpassphrase(
            prompt: *const libc::c_char,
            buffer: *mut libc::c_char,
            size: libc::size_t,
            flags: libc::c_int,
        ) -> *mut libc::c_char;
    }
    let mut buffer = [0u8; 4098];
    // SAFETY: the C string is terminated and the output buffer is writable.
    let result = unsafe {
        readpassphrase(
            c"Gmail OAuth client secret: ".as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            0x02,
        )
    };
    anyhow::ensure!(
        !result.is_null(),
        "could not read Gmail client secret; use --client-secret-file"
    );
    // SAFETY: a successful readpassphrase call NUL-terminates the buffer.
    let secret = unsafe { std::ffi::CStr::from_ptr(result) }
        .to_str()
        .map(str::to_owned)
        .context("invalid Gmail client secret encoding");
    buffer.fill(0);
    secret
}

#[cfg(not(target_os = "macos"))]
fn prompt_secret() -> Result<String> {
    bail!("mail setup requires the macOS Keychain")
}

fn prompt_address() -> Result<String> {
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "give the Outlook mailbox address with --address"
    );
    eprint!("Primary Outlook mailbox address: ");
    {
        use std::io::Write;
        std::io::stderr().flush()?;
    }
    let mut address = String::new();
    std::io::stdin()
        .read_line(&mut address)
        .context("reading mailbox address")?;
    Ok(address.trim().to_owned())
}

pub(super) fn from(message: &MailNeed) -> String {
    if message.from_name.is_empty() {
        message.from_address.clone()
    } else {
        format!("{} <{}>", message.from_name, message.from_address)
    }
}

fn print_header(message: &MailNeed) {
    let date = time::OffsetDateTime::from_unix_timestamp(message.received_ms.div_euclid(1000))
        .map(|date| date.to_string())
        .unwrap_or_else(|_| message.received_ms.to_string());
    let subject = if message.subject.is_empty() {
        "(no subject)"
    } else {
        &message.subject
    };
    if message.subject.contains('\n') {
        // The daemon delimits each untrusted field. Print the frames verbatim.
        println!(
            "From name\n{}\nFrom address\n{}\nSubject\n{}",
            message.from_name, message.from_address, message.subject
        );
    } else {
        println!("{}  {subject}", from(message));
    }
    println!("  {date}  {}", message.id);
}
