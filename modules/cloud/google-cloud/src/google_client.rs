//! Confine native host access to the invocation thread. The REST worker sends
//! only typed requests, including ciphertext for credential imports.
use crate::{
    google::{Error, Result},
    hosting::Site,
};
use sinomo_module_api::{
    host::InvocationHost,
    vault::{
        self as wire, FirebaseAction, FirebaseSite, ModuleSecretRequest as Request,
        ModuleSecretReply as Reply,
    },
};
use std::sync::mpsc;
use zeroize::Zeroizing;

pub(crate) type Pending = (Request, mpsc::SyncSender<Result<Reply>>);
pub(crate) struct Client(pub mpsc::SyncSender<Pending>);
pub(crate) fn service(host: Option<&InvocationHost>, request: Pending) {
    let (request, reply) = request;
    let result=host.ok_or_else(||Error::from("An approved Google Cloud vault invocation is required.")).and_then(|h|{
        // The borrowed handle is used on its originating invocation thread.
        unsafe {h.call_sobj(wire::INTERFACE,wire::VERSION,wire::ACCESS,&request)}
            .map_err(|_|Error::from("Module vault unavailable. Check the approved module and credential replica."))
    });
    let _ = reply.send(result);
}
impl Client {
    pub fn call(&self, request: Request) -> Result<Reply> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.0
            .send((request, tx))
            .map_err(|_| Error::from("Module vault invocation closed."))?;
        match rx
            .recv()
            .map_err(|_| Error::from("Module vault reply lost."))??
        {
            Reply::Reconnect => Err(Error::InvalidGrant),
            Reply::ReviewSite => {
                Err("Site ownership, approved action or reviewed release changed.".into())
            }
            Reply::Unavailable => Err(
                "Vault unavailable or operation outcome unknown. Inspect the site before retrying."
                    .into(),
            ),
            value => Ok(value),
        }
    }
    fn binding(
        &self,
        target: &Site,
        allowed: &[String],
    ) -> Result<(FirebaseSite, Vec<FirebaseAction>)> {
        let site = serde_json::from_value(
            serde_json::to_value(target).map_err(|_| Error::from("Invalid site."))?,
        )
        .map_err(|_| Error::from("Invalid site."))?;
        let actions = allowed
            .iter()
            .map(|v| {
                serde_json::from_value(v.as_str().into())
                    .map_err(|_| Error::from("Invalid site action."))
            })
            .collect::<Result<_>>()?;
        Ok((site, actions))
    }
    fn seal(&self, name: &str, value: wire::InputValue) -> Result<Vec<u8>> {
        let Reply::Recipient { key, namespace } = self.call(Request::Recipient)? else {
            return Err("Invalid vault recipient.".into());
        };
        let recipient: age::x25519::Recipient = key
            .parse()
            .map_err(|_| Error::from("Invalid vault recipient."))?;
        let input = wire::PrivateInput {
            namespace,
            module: crate::MODULE.into(),
            name: name.into(),
            expected_revision: None,
            value,
        };
        let raw = Zeroizing::new(
            serde_json::to_vec(&input).map_err(|_| Error::from("Cannot seal credential."))?,
        );
        age::encrypt(&recipient, &raw).map_err(|_| Error::from("Cannot seal credential."))
    }
    pub fn seal_proof(
        &self,
        name: &str,
        target: &Site,
        allowed: &[String],
        client_id: String,
        redirect: String,
        verifier: String,
        expires_ms: i64,
    ) -> Result<Vec<u8>> {
        let (site, actions) = self.binding(target, allowed)?;
        self.seal(
            name,
            wire::InputValue::FirebaseProof(wire::FirebaseProof {
                site,
                actions,
                client_id,
                redirect,
                verifier,
                expires_ms,
            }),
        )
    }
    fn connect(
        &self,
        name: &str,
        site: FirebaseSite,
        actions: Vec<FirebaseAction>,
        value: wire::InputValue,
    ) -> Result<String> {
        let envelope = self.seal(name, value)?;
        match self.call(Request::ConnectFirebase {
            name: name.into(),
            envelope,
            site,
            actions,
        })? {
            Reply::Stored { reference, .. } => Ok(reference),
            _ => Err("Invalid vault receipt.".into()),
        }
    }
    pub fn complete(
        &self,
        name: &str,
        target: &Site,
        allowed: &[String],
        proof: Vec<u8>,
        code: String,
        client_secret: Option<String>,
    ) -> Result<String> {
        let (site, actions) = self.binding(target, allowed)?;
        self.connect(
            name,
            site,
            actions,
            wire::InputValue::FirebaseCode {
                proof,
                code,
                client_secret,
            },
        )
    }
    pub fn store(
        &self,
        name: &str,
        target: &Site,
        allowed: &[String],
        tokens: serde_json::Value,
    ) -> Result<String> {
        let (site, actions) = self.binding(target, allowed)?;
        self.connect(
            name,
            site.clone(),
            actions.clone(),
            wire::InputValue::Firebase {
                site,
                actions,
                tokens,
            },
        )
    }
}
