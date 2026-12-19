//! The requests this machine addresses to another that hosts a member,
//! through the authority it serves or joined (D367).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::away::{Away, Wait, wait_body};
use crate::broker::{ELSEWHERE_WAIT, Elsewhere};
use crate::feed::{Reserve, Reserved};
use crate::herd_log::{Follow, HerdLog};
use crate::host_loop::requests::{self, Done, Request, WriteIds};
use crate::serve;

pub struct Addressed {
    label: String,
    pairing: Box<dyn Fn() -> Result<serve::Joined> + Sync>,
    /// What to do when the authority can't be reached.
    unreached: &'static str,
    serves: bool,
    joined: bool,
}

impl Addressed {
    pub fn new(
        label: String,
        pairing: Box<dyn Fn() -> Result<serve::Joined> + Sync>,
        unreached: &'static str,
        serves: bool,
    ) -> Self {
        Addressed {
            label,
            pairing,
            unreached,
            serves,
            joined: false,
        }
    }

    /// A machine serving its own authority, through the device `serve` pairs for its CLI.
    pub fn serving(config: PathBuf, label: String) -> Self {
        let pairing = Box::new(move || serve::local(&config));
        let unreached =
            "start `loopherd authority serve`, or restart it to pair this machine's CLI anew";
        Addressed::new(label, pairing, unreached, true)
    }

    /// A machine paired with a remote authority, through its pairing.
    pub fn paired(config: PathBuf, label: String) -> Self {
        let pairing = Box::new(move || serve::joined(&config));
        Addressed::new(label, pairing, "check the authority is up", false)
    }

    /// A machine joined to an authority, which hosts no herd of its own.
    pub fn joined(config: PathBuf, label: String) -> Self {
        Addressed {
            joined: true,
            ..Addressed::paired(config, label)
        }
    }
}

impl Elsewhere for Addressed {
    fn label(&self) -> &str {
        &self.label
    }

    fn serves(&self) -> bool {
        self.serves
    }

    fn joined(&self) -> bool {
        self.joined
    }

    fn send(&self, herd: &str, host: &str, request: &Request, wait: Duration) -> Result<Done> {
        self.request(herd, Some(host), request, wait)
    }

    fn away(&self, herd: &str) -> Result<Away> {
        let pairing = (self.pairing)()?;
        match pairing.log.snapshot(herd) {
            Ok(snapshot) => Ok(Away::of(&snapshot.state)),
            Err(e) => bail!("read {herd} from {}: {e}; {}", pairing.url, self.unreached),
        }
    }

    fn set_waiting(&self, herd: &str, member: &str, wait: Option<&Wait>) -> Result<()> {
        let pairing = (self.pairing)()?;
        let id = WriteIds::new(&pairing.device).next_id();
        if let Err(e) = pairing.log.append(herd, &id, wait_body(member, wait)) {
            bail!("write {herd} to {}: {e}", pairing.url);
        }
        Ok(())
    }
}

impl Reserve for Addressed {
    /// Sent to no host, so the herd's host's runner arbitrates it.
    fn reserve(&self, herd: &str, member: &str, card: &str) -> Result<Reserved> {
        let request = Request::Reserve {
            member: member.into(),
            card: card.into(),
        };
        let done = self.request(herd, None, &request, ELSEWHERE_WAIT)?;
        if done.code == 0 {
            return Ok(Reserved::Granted);
        }
        match requests::holder_named(member, &done.message) {
            Some(host) => Ok(Reserved::HeldBy(host)),
            None => bail!("{}", done.message),
        }
    }
}

impl Addressed {
    fn request(
        &self,
        herd: &str,
        to: Option<&str>,
        request: &Request,
        wait: Duration,
    ) -> Result<Done> {
        let pairing = (self.pairing)()?;
        // One quick try, as a write the authority may not have taken is retried for seconds.
        if let Err(e) = pairing.log.herds() {
            bail!("reach {}: {e}; {}", pairing.url, self.unreached);
        }
        let log = &pairing.log;
        let follow =
            |herd: &str, cursor: u64| Box::new(log.follow(herd, cursor)) as Box<dyn Follow>;
        let id = WriteIds::new(&pairing.device).next_id();
        requests::send(log, &follow, herd, &id, request, to, wait)
    }
}
