//! droid is unavailable until its provider host is installed.
#[cfg(test)]
mod permissions;
#[cfg(test)]
mod stage;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire;

#[derive(Default)]
pub(super) struct Host {
    #[cfg(test)]
    stage: Option<stage::Transport>,
}

#[cfg(not(test))]
impl super::ProviderHost for Host {}
