#[cfg(test)]
mod acceptance;
mod audit;
mod backup;
mod channel;
mod forms;
mod mail;
mod mcp;
mod model;
mod net;
mod proxy;
mod runtime;
mod schedules;
mod security;
mod settings;
mod siwc;
mod store;
mod web;
mod workers;

mod application;
mod commands;

pub use application::App;

fn main() -> std::process::ExitCode {
    match application::configure() {
        Ok(builder) => builder.run(),
        Err(error) => {
            eprintln!("{error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
