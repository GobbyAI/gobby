//! Reset the installed user's web password offline using the process's own streams.

use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::{Result, anyhow, bail, ensure};
use gobby_core::activation;
use gobby_core::hub_identity::{IdentityError, require_sole_user};
use gobby_core::postgres::connect_readwrite_without_grant;
use postgres::Client;

use super::Caller;
use crate::auth_family::password::hash_password;
use crate::startup::hub::resolve_database_url;

pub(super) fn run(caller: Caller) -> i32 {
    let stdin = io::stdin();
    let mut piped = (!stdin.is_terminal()).then(|| stdin.lock());
    let result = reset(
        || activation::refusal("auth credentials", caller.agent_token_present()),
        || {
            let url = resolve_database_url()
                .map_err(|_| anyhow!("No PostgreSQL database is configured"))?;
            connect_readwrite_without_grant(&url)
                .map_err(|_| anyhow!("Cannot open PostgreSQL database"))
        },
        |prompt| {
            let mut stderr = io::stderr().lock();
            write!(stderr, "{prompt}: ")?;
            stderr.flush()?;
            drop(stderr);
            if let Some(input) = piped.as_mut() {
                read_piped_line(input)
            } else {
                let term = console::Term::stderr();
                if !term.is_term() {
                    return Err(io::Error::other(
                        "No terminal available for hidden password input",
                    ));
                }
                term.read_secure_line().map(Some)
            }
        },
        &mut io::stdout().lock(),
    );
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "Error: {error}");
            1
        }
    }
}

fn read_piped_line(input: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}

fn reset(
    refusal: impl FnOnce() -> Option<&'static str>,
    connect: impl FnOnce() -> Result<Client>,
    mut read: impl FnMut(&str) -> io::Result<Option<String>>,
    output: &mut impl Write,
) -> Result<()> {
    if let Some(reason) = refusal() {
        bail!("{reason}");
    }
    let mut client = connect()?;
    let id = require_sole_user(&mut client).map_err(identity_error)?;
    let email: String = client
        .query_one("SELECT email FROM users WHERE id = $1", &[&id])
        .map_err(|_| anyhow!("Cannot read the installed user"))?
        .get(0);
    writeln!(output, "Resetting web UI password for {email}.")?;
    output.flush()?;
    let mut read_prompt = |prompt| {
        read(prompt)
            .map_err(|_| anyhow!("Cannot read password input"))?
            .ok_or_else(|| anyhow!("Aborted!"))
    };
    let hash = loop {
        let password = read_prompt("New password")?;
        if password.is_empty() {
            continue;
        }
        let confirmation = read_prompt("Repeat for confirmation")?;
        if password == confirmation {
            break hash_password(&password)?;
        }
        writeln!(output, "Error: The two entered values do not match.")?;
        output.flush()?;
    };

    let db_error = |_| anyhow!("Cannot update the installed user's password");
    let mut transaction = client.transaction().map_err(db_error)?;
    transaction
        .batch_execute("LOCK TABLE users IN SHARE ROW EXCLUSIVE MODE")
        .map_err(db_error)?;
    ensure!(
        require_sole_user(&mut transaction).map_err(identity_error)? == id,
        "The installed user changed while reading password input"
    );
    transaction
        .execute(
            "UPDATE users SET password_hash = $1, updated_at = CURRENT_TIMESTAMP WHERE id = $2",
            &[&hash, &id],
        )
        .map_err(db_error)?;
    transaction
        .execute("DELETE FROM auth_sessions WHERE user_id = $1", &[&id])
        .map_err(db_error)?;
    transaction.commit().map_err(db_error)?;
    writeln!(output, "Password updated for {email}.")?;
    Ok(())
}

fn identity_error(error: IdentityError) -> anyhow::Error {
    match error {
        error @ IdentityError::NoSoleUser(_) => error.into(),
        _ => anyhow!("Cannot read the installed user"),
    }
}

#[cfg(test)]
#[path = "auth_credentials/tests.rs"]
mod tests;
