//! Credential-bearing requests leave only from the approved executor. Both
//! integrations have a bounded request and response contract with a pinned origin.
use futures_util::StreamExt;
use sinomo_runtime::api::vault::{
    CredentialEffectError as Error, CredentialGuard, SecretValue, VaultAction,
    records::{self, LoginValue, PrivateFields, RecordOperation},
};
use serde_json::{Value, json};
use std::time::Duration;
use zeroize::Zeroizing;

pub(crate) async fn execute(
    action: &VaultAction,
    secret: &SecretValue,
    guard: &CredentialGuard<'_>,
) -> Result<Value, Error> {
    send(&client()?, action, secret, guard).await
}
fn client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| Error::Unavailable)
}

pub(crate) async fn record_status(
    endpoint: &str,
    receipt: &sinomo_runtime::core::Id,
    guard: &CredentialGuard<'_>,
) -> records::RecordOutcome {
    let Ok(client) = client() else {
        return records::RecordOutcome::Unknown;
    };
    lookup(&client, endpoint, receipt, guard).await
}
async fn lookup(
    client: &reqwest::Client,
    endpoint: &str,
    receipt: &sinomo_runtime::core::Id,
    guard: &CredentialGuard<'_>,
) -> records::RecordOutcome {
    use records::RecordOutcome::*;
    if !records::approved_endpoint(endpoint) {
        return Unknown;
    }
    let request = client
        .head(endpoint)
        .header("accept", records::RECEIPT_MEDIA_TYPE)
        .header("idempotency-key", receipt.as_str())
        .timeout(Duration::from_secs(5));
    if guard().await.is_err() {
        return Unknown;
    }
    let Ok(response) = request.send().await else {
        return Unknown;
    };
    let headers = response.headers();
    let single_header = |name: &'static str| {
        let mut values = headers.get_all(name).iter();
        let value = values.next()?.to_str().ok()?;
        values.next().is_none().then_some(value)
    };
    if response.status() != reqwest::StatusCode::OK
        || single_header("idempotency-key") != Some(receipt.as_str())
        || !single_header("content-type").is_some_and(|v| {
            v.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case(records::RECEIPT_MEDIA_TYPE)
        })
    {
        return Unknown;
    }
    match single_header(records::RECEIPT_OUTCOME_HEADER) {
        Some("completed") => Completed,
        Some("not_applied") => NotApplied,
        _ => Unknown,
    }
}
async fn send(
    client: &reqwest::Client,
    action: &VaultAction,
    secret: &SecretValue,
    guard: &CredentialGuard<'_>,
) -> Result<Value, Error> {
    let VaultAction::Record {
        binding,
        invocation,
        invoice,
    } = action
    else {
        return Err(Error::Invalid);
    };
    let (endpoint, field) = binding.recipient().ok_or(Error::Invalid)?;
    let url = reqwest::Url::parse(endpoint).map_err(|_| Error::Invalid)?;
    if url.scheme() != "https"
        || url.host().is_none()
        || url.password().is_some()
        || !url.username().is_empty()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(Error::Invalid);
    }
    let request = client
        .post(url)
        .header("idempotency-key", invocation.as_str());
    let request = if let Some(name) = field {
        if invoice.is_some() {
            return Err(Error::Invalid);
        }
        let fields: PrivateFields =
            serde_json::from_str(secret.expose_secret()).map_err(|_| Error::Invalid)?;
        let value = fields.get(name).ok_or(Error::Invalid)?;
        request.json(&json!({(name):value.expose_secret()}))
    } else {
        let id = invoice
            .as_deref()
            .filter(|id| records::valid_invoice(id))
            .ok_or(Error::Invalid)?;
        let login: LoginValue =
            serde_json::from_str(secret.expose_secret()).map_err(|_| Error::Invalid)?;
        request
            .basic_auth(
                login.username.expose_secret(),
                Some(login.password.expose_secret()),
            )
            .json(&json!({"invoice":id}))
    };
    guard().await?;
    let response = request.send().await.map_err(|_| Error::Uncertain)?;
    if !response.status().is_success() {
        return Err(Error::Upstream(response.status().as_u16()));
    }
    let mut raw = Zeroizing::new(Vec::new());
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| Error::Uncertain)?;
        if chunk.len() > 16384usize.saturating_sub(raw.len()) {
            return Err(Error::Uncertain);
        }
        raw.extend_from_slice(&chunk);
    }
    let reply: Value = serde_json::from_slice(&raw).map_err(|_| Error::Uncertain)?;
    match binding.operation {
        RecordOperation::Invoice => {
            if reply["invoice"].as_str() != invoice.as_deref() {
                return Err(Error::Uncertain);
            }
            let status = match reply["status"].as_str() {
                Some("paid") => "paid",
                Some("open") => "open",
                Some("overdue") => "overdue",
                Some("not_found") => "not_found",
                _ => return Err(Error::Uncertain),
            };
            Ok(json!({"invoice":invoice,"status":status,"receipt":invocation}))
        }
        RecordOperation::Submit => {
            let accepted = reply["accepted"].as_bool().ok_or(Error::Uncertain)?;
            Ok(json!({"accepted":accepted,"receipt":invocation}))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    use sinomo_runtime::{
        api::vault::{ItemRef, records::RecordBinding},
        core::Id,
    };
    #[tokio::test]
    #[ignore = "requires OpenSSL and Python for the disposable HTTPS recipient"]
    async fn a_recipient_gets_only_its_approved_operation_and_an_echo_stays_private() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let openssl = |args: &[&str]| {
            assert!(
                Command::new("openssl")
                    .current_dir(dir)
                    .args(args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            )
        };
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=Vault Fixture CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-keyout",
            "ca-key",
            "-out",
            "ca",
        ]);
        openssl(&[
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-keyout",
            "key",
            "-out",
            "request",
        ]);
        std::fs::write(
            dir.join("extensions"),
            "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n",
        )
        .unwrap();
        openssl(&[
            "x509",
            "-req",
            "-in",
            "request",
            "-CA",
            "ca",
            "-CAkey",
            "ca-key",
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            "extensions",
            "-out",
            "cert",
        ]);
        let script = r#"
import ssl,json,base64,socket
from http.server import BaseHTTPRequestHandler,HTTPServer
class Handler(BaseHTTPRequestHandler):
 def log_message(self,*args): pass
 def do_POST(self):
  value=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
  assert self.headers['Idempotency-Key']
  if self.path=='/invoice':
   assert self.headers['Authorization']=='Basic '+base64.b64encode(b'private-user:private-password').decode() and value=={'invoice':'INV123'}
   status,reply=200,{'invoice':'INV123','status':'paid','debug':'private-password'}
  elif self.path=='/field':
   assert not self.headers.get('Authorization') and value=={'account':'private-field'}
   status,reply=200,{'accepted':True,'receipt':'private-field'}
  elif self.path=='/lost':
   with open('calls','a') as log: log.write(self.path+'\n')
   with open('receipt','w') as log: log.write(self.headers['Idempotency-Key'])
   self.connection.shutdown(socket.SHUT_RDWR);self.connection.close();return
  else: raise ValueError('wrong path')
  with open('calls','a') as log: log.write(self.path+'\n')
  data=json.dumps(reply).encode();self.send_response(status);self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data)
 def do_HEAD(self):
  assert not self.headers.get('Authorization') and not self.headers.get('Cookie') and self.headers.get('Content-Length','0')=='0'
  assert self.headers['Accept']=='application/vnd.sinomo.record-receipt.v1+json'
  receipt=self.headers['Idempotency-Key'];assert receipt==open('receipt').read()
  self.send_response(404 if self.path=='/absent' else 302 if self.path=='/redirect' else 200)
  self.send_header('Content-Type','text/plain' if self.path=='/unrelated' else self.headers['Accept'])
  self.send_header('Idempotency-Key','wrong-id' if self.path=='/mismatch' else receipt)
  self.send_header('Sinomo-Receipt-Outcome','not_applied' if self.path=='/rejected' else 'completed')
  if self.path=='/conflict':self.send_header('Sinomo-Receipt-Outcome','not_applied')
  if self.path=='/redirect':self.send_header('Location','/lost')
  self.end_headers()
  with open('checks','a') as log:log.write(self.path+'\n')
import signal
signal.alarm(30)
server=HTTPServer(('127.0.0.1',0),Handler)
ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);ctx.load_cert_chain('cert','key')
server.socket=ctx.wrap_socket(server.socket,server_side=True);print(server.server_port,flush=True)
for _ in range(10): server.handle_request()
"#;
        let mut child = Command::new("python3")
            .current_dir(dir)
            .args(["-u", "-c", script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let base = format!("https://127.0.0.1:{}", port.trim());
        let certificate =
            reqwest::Certificate::from_pem(&std::fs::read(dir.join("ca")).unwrap()).unwrap();
        let client = reqwest::Client::builder()
            .tls_certs_merge([certificate])
            .retry(reqwest::retry::never())
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let reference = ItemRef {
            item: Id::generate(),
            owner_key: [5; 32],
        };
        let action = |op, path: &str, invoice: Option<String>| VaultAction::Record {
            binding: RecordBinding {
                reference: reference.clone(),
                operation: op,
                destination: format!("{base}{path}"),
            },
            invocation: Id::generate(),
            invoice,
        };
        let allowed = || -> sinomo_runtime::api::vault::CredentialGuardFuture<'static> {
            Box::pin(async { Ok(()) })
        };
        let denied = || -> sinomo_runtime::api::vault::CredentialGuardFuture<'static> {
            Box::pin(async { Err(Error::Invalid) })
        };
        let login =
            SecretValue::new(r#"{"username":"private-user","password":"private-password"}"#.into());
        let invoice = action(RecordOperation::Invoice, "/invoice", Some("INV123".into()));
        assert!(send(&client, &invoice, &login, &denied).await.is_err());
        let outcome = send(&client, &invoice, &login, &allowed).await.unwrap();
        assert_eq!(outcome["status"], "paid");
        assert!(!outcome.to_string().contains("private-"));
        let fields =
            SecretValue::new(r#"{"account":"private-field","other":"never-submit"}"#.into());
        let outcome = send(
            &client,
            &action(RecordOperation::Submit, "/field#field=account", None),
            &fields,
            &allowed,
        )
        .await
        .unwrap();
        assert_eq!(outcome["accepted"], true);
        assert!(!outcome.to_string().contains("private-"));
        let lost = action(RecordOperation::Submit, "/lost#field=account", None);
        let VaultAction::Record { invocation, .. } = &lost else {
            unreachable!()
        };
        assert!(matches!(
            send(&client, &lost, &fields, &allowed).await,
            Err(Error::Uncertain)
        ));
        assert_eq!(
            lookup(&client, &format!("{base}/lost"), invocation, &denied).await,
            records::RecordOutcome::Unknown
        );
        for (path, outcome) in [
            ("/lost", records::RecordOutcome::Completed),
            ("/rejected", records::RecordOutcome::NotApplied),
            ("/absent", records::RecordOutcome::Unknown),
            ("/mismatch", records::RecordOutcome::Unknown),
            ("/unrelated", records::RecordOutcome::Unknown),
            ("/redirect", records::RecordOutcome::Unknown),
            ("/conflict", records::RecordOutcome::Unknown),
        ] {
            assert_eq!(
                lookup(&client, &format!("{base}{path}"), invocation, &allowed).await,
                outcome
            );
        }
        assert!(child.wait().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(dir.join("calls"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["/invoice", "/field", "/lost"]
        );
    }
}
