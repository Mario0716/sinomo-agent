# Cluster Operations

This guide is for operators creating and maintaining a trusted Sinomo cluster.
For identity, consensus, and failure semantics, see the
[clustering architecture](../clustering-architecture.md).

Command syntax can change with the installed binary. Use
`sinomo cluster help` as the final reference.

## Before You Start

Each machine needs:

- a Sinomo installation;
- a running main daemon;
- a distinct, persistent `SINOMO_DATA_DIR`;
- network reachability to an existing cluster member when joining.

Check the local processes before changing cluster state:

```sh
sinomo daemon status
sinomo daemon shadow status
```

The shadow daemon is a recovery endpoint. It is not a separate cluster member.

## Create a Cluster

A normal standalone installation is a one-node cluster:

```sh
sinomo cluster init --name home
sinomo cluster status
```

Cluster initialization assigns the local installation its cluster and node
identity. Do not initialize a second cluster on a machine that is meant to join
an existing one.

## Add a Node

On an existing member, create a short-lived invite. Provide an introducer address
that the new node can reach:

```sh
sinomo cluster invite \
  --introducer 192.168.1.10:21353 \
  --output join.txt
```

Transfer `join.txt` through a trusted channel. On the new machine:

```sh
sinomo cluster join join.txt --name laptop
```

Then verify the result from either member:

```sh
sinomo cluster status
sinomo cluster health
sinomo cluster peers
```

Invites are credentials. Keep their lifetime short and do not commit them to a
repository or place them in a shared workspace.

## Inspect Health

Use the least invasive command that answers the question:

| Command | Use |
|---|---|
| `sinomo cluster status` | Cluster/local identity, local membership state, term, KV revision/snapshot, member count, and state path. |
| `sinomo cluster health` | Per-node reachability, version, platform, and rollout state. |
| `sinomo cluster peers` | Known members with node ID, display name, descriptive role, and membership state. |
| `sinomo cluster doctor` | Endpoint, reachability, stale-status, and storage diagnostics. |

For a rollout problem, combine these checks with
`sinomo rollout diagnostics`; see [rollout operations](rollout-operations.md).

## Roles and Membership

The descriptive node role and control-plane authority are separate:

```sh
NODE_ID=your-node-id
sinomo cluster role "$NODE_ID" workstation
sinomo cluster state-authority "$NODE_ID" observer
sinomo cluster remove "$NODE_ID"
```

Use `role` to describe placement intent such as workstation, mobile, server, or
sensor. Use `state-authority` only when deliberately changing replicated state
membership. Keep an odd number of reliable authority nodes when possible;
intermittent laptops and mobile devices should normally not be required for
quorum.

Membership changes (`invite`, `join`, `rename`, `role`, `state-authority`,
`promote`, `remove`, and `leave`) execute through the running main daemon's
cluster-control service. The CLI does not open daemon-owned Raft state.
Promotion retains the existing learner catch-up proof and committed
configuration-change checks.

The `state-authority` command uses operator-facing tokens that map to the
underlying membership roles:

| Command token | Membership role | Meaning |
|---|---|---|
| `authority` | voter | Participates in quorum and replicates state. |
| `replica` | learner | Replicates/catches up but does not vote. |
| `observer` | non-voting | Remains an authorized member without a vote. |

Join and reconfiguration output can temporarily show learner/catch-up state.
These roles are independent from `cluster role` values such as workstation or
mobile.

`cluster remove` rejects members that still hold state authority. Confirm the
remaining authority set is healthy before changing or removing a member.

## Move or Leave a Cluster

Preview a move without changing local state:

```sh
INVITE_PATH=/trusted/path/to/join.txt
sinomo cluster migrate plan "$INVITE_PATH"
```

Joining another cluster from a settled one-node cluster uses the migration path.
The old cluster state is quarantined locally as recovery evidence; target
cluster state becomes authoritative. Shared DFS data is not silently merged.

To leave the current cluster and return the installation to a fresh one-node
cluster:

```sh
sinomo cluster leave
```

The old cluster state is quarantined locally, and the main daemon stops so its
supervisor can restart it with the new cluster identity.

Treat migration and leave as state transitions, not cleanup commands. Verify
the current cluster, node identity, and data directory before running them.

## Advertise Explicit Endpoints

Automatic discovery is sufficient on many LANs. For NAT, port forwarding, or a
machine with several interfaces, define externally reachable endpoints in:

```text
$SINOMO_DATA_DIR/configs/cluster/endpoints.json
```

Example:

```json
{
  "main": [
    {
      "address": "tcp://198.51.100.76:21353",
      "scope": "internet-direct"
    }
  ],
  "shadow": [
    {
      "address": "tcp://198.51.100.76:21354",
      "scope": "internet-direct"
    }
  ]
}
```

Only advertise addresses that route to this installation. A malformed endpoint
file is reported as a configuration error rather than ignored.

## Provider credential cutover

Choose which node will hold each account. On that node, `sinomo vault
prepare-provider PROVIDER ACCOUNT account` imports the retained account key
and returns a vault reference. Use `file` or `legacy-file` to select the
corresponding Sinomo-owned credential file explicitly. Preparation preserves
the source and can resume after a restart.

Before publishing, upgrade every Raft voter to a vault-aware build. Keep that
build available for recovery. The cutover changes the minimum writer protocol
for the entire cluster, including unrelated settings. A node that accepts the
cutover log entry durably upgrades its Raft file format before acknowledging
it. An interrupted attempt can therefore leave individual nodes upgraded while
the cluster still needs to finish publication.

Run the command from an enrolled operator node. Supply one binding for each
retained inline key. The holder must be reachable and able to verify its
encrypted copy. A cluster with no inline keys can activate the floor without
supplying bindings.

```sh
sinomo vault cutover-providers "openai/work=$HOLDER_NODE/$VAULT_REFERENCE"
```

Each current Raft voter confirms the pending operator request and signs the
specific publication. The leader verifies every voter signature and the
observed configuration, membership and item revisions before admitting the
cutover. For a retained Sinomo-owned provider file, run
`sinomo vault bind-provider-file PROVIDER ACCOUNT file REFERENCE` on its
holder after publication. Select `legacy-file` for the older location.
A shared file stays in place until every configured account for that provider
has a vault binding.

For node-local provider settings, use `local-account` or `legacy-account`
with `prepare-provider`. Run `cutover-local-providers current` or
`cutover-local-providers legacy` with the same binding syntax on that node.
The local publisher verifies the original document, adds the selected accounts to cluster settings and preserves existing cluster options. It leaves the source intact if a cluster account already points to a different item.

After cutover, use a vault-aware daemon for recovery.
An older binary cannot write the migrated Raft state. Historical logs and
backups may still contain old credentials. Rotate or revoke those credentials
at the upstream provider.

## Local credentials and cluster publication

On a fresh device, open **Settings → Credentials → Create local vault** and
confirm a local passphrase. You can save, edit and reveal local items before
running a daemon or joining a cluster. Reopen them with **Open local items**.
Keep an encrypted local archive and its recovery identity on separate storage.

```sh
sinomo vault init
sinomo vault add-fields personal customer_id --local
sinomo vault list --local
sinomo vault reveal "$ITEM" --local --field customer_id
```

Joining a cluster and enrolling the device leave local items private. To share
an item, first enroll the owner and each intended holder through **Vault
settings → Enroll this device** or `sinomo vault enroll` on that device.
Open the local item on the owner, enter any additional holder node IDs, and choose
**Review cluster publication**. Check the cluster, item, and every holder, then
reauthenticate and choose **Approve publication**. The owner remains a holder.
The cluster item keeps its reference and starts with no agent grants.

```sh
sinomo vault publish "$ITEM" "$HOLDER" --preview
sinomo vault publish "$ITEM" "$HOLDER"
```

After an interruption, reopen the local item and resume publication. The vault
keeps the encrypted source while it checks the cluster decision. To cancel,
choose **Cancel pending publication** or run
`sinomo vault cancel-publication "$ITEM"`. A confirmed publication stays in
the cluster library. A confirmed cancellation makes the local item editable again.

### Recover local items on another device

Open **Credentials → Open local items → Vault settings**. Under **Local recovery**,
choose the items, enter a new archive path and the public recovery recipient,
then reauthenticate and choose **Back up selected local items**. You can also
start from **Back up this item** in the item’s detail view. To create a recovery
identity, enter a new absolute path outside the Sinomo data directory and choose
**Create recovery key**. Keep the private identity file separately from the archive.

```sh
sinomo vault recovery-key /secure/recovery/local.agekey
sinomo vault backup --local /backups/personal.age "$RECOVERY_RECIPIENT" "$ITEM"
```

Omit the item references to export the entire local library. Each selected item
must still be local. Resolve any pending cluster publication for a selected item
before exporting it.

On the destination, initialize a local vault and open its **Local recovery**
settings. Enter the archive and private recovery identity paths, choose
**Preview restore**, review the names and new local references, then
reauthenticate and choose **Approve restore**. Both devices can be offline.

```sh
sinomo vault restore --local /backups/personal.age /secure/recovery/local.agekey --preview
sinomo vault restore --local /backups/personal.age /secure/recovery/local.agekey
```

The destination stores new local copies under its own passphrase. The source
items stay available on the original device. Restore creates no grants,
replicas, or provider links. Retrying the same archive on the same vault keeps
the recorded mappings, including after a copy is edited, published, or deleted.
A separately exported archive is a new snapshot. Use cluster recovery for
archives made from published items.

## Delegated logins and private fields

In **Settings → Credentials**, enter the local vault passphrase and choose
**Open library**. Search by name or type and select an item held on this
device. On the owner node, **Access → Grant use** lets you choose a requesting
node, workload, permitted action and duration. Choose a conversation to grant
access to an enabled agent participant. Review the exact destination and any
selected field, then reauthenticate to approve. A changed item requires a
fresh review. **Replicas** shows custody separately. Check a candidate node’s
enrollment before approving an encrypted copy. **Activity** shows receipts
from reachable holders and identifies gaps in the history.

When a chat agent needs access, it can request an action and its exact HTTPS
destination. In the chat, choose **Review in Credentials**, authenticate, and
select a matching item owned on this device. Check the requesting agent,
node, field and duration, then choose **Review grant** and confirm. The agent
receives only the approved action and its result. Keep passwords and private
field values in the Credentials screen.

Use **Settings → Credentials** on an approved node or enter a value at a private
terminal. The login adapter supports HTTPS billing services that accept Basic
authentication, an invoice lookup request, and a bounded status response. The
field adapter sends one named JSON field to the HTTPS recipient the user approves.

```sh
sinomo vault add-login work-billing https://billing.example.com/api/invoice-status
sinomo vault add-fields billing-profile customer_id
sinomo vault add-note personal
```

Choose the item, requesting node and authenticated workload when granting use.
An invoice grant uses the exact billing endpoint. A field grant includes the
field name in the destination. For example, the following grant lets one
agent session submit the saved customer ID once.

```sh
sinomo vault grant "$ITEM" "$NODE" "$MEMBER_KEY" "agent-session/$SESSION" \
  'https://billing.example.com/api/customer#field=customer_id' \
  --operation record.field.submit --lifetime once
```

Use `record.invoice.lookup` for invoices. Select `session` for the current
authenticated session or `ongoing` for continuing use. A one-use grant is
consumed at admission. Each delegated invocation has one receipt ID across the
agent tool, vault activity and the HTTPS recipient's `Idempotency-Key`. A lost
reply leaves the outcome unknown. Keep the receipt before considering a new
submission or granting another use. The agent sees the approved action and
its result. Private notes have no delegated action.

Use `sinomo vault recent "$ITEM"` to review operations on reachable approved
holders. To allow private human reveal on another device, the owner selects
the item, opens **Replicas**, chooses **Allow reveal** for a current holder,
and confirms with the local passphrase. The holder opens the item under
**Manage**, reauthenticates, and chooses the value to display. Logins offer
username and password separately. Named fields are selected individually.
Use **Revoke reveal** on the owner to withdraw this permission.

```sh
sinomo vault allow-reveal "$ITEM" "$HOLDER"       # on the owner
sinomo vault reveal "$ITEM" --field customer_id  # on the approved holder
sinomo vault revoke-reveal "$ITEM" "$HOLDER"      # on the owner
```

For a private note or plain secret, omit `--field`. Each cluster reveal
checks current membership, approval, and the local item revision. A holder
without quorum access must reconnect before revealing. The private view
closes after 30 seconds, or you can hide it earlier. Close the protected
surface before enabling remote management.

### Check a submission after a lost reply

On the item owner, open **Credentials → Activity**, select the operation's
receipt or enter the ID from chat, then choose **Check receipt** and
authenticate. The same check is available from a private terminal.

```sh
sinomo vault recent "$ITEM"
sinomo vault reconcile "$ITEM" "$RECEIPT"
```

The cluster keeps an opaque admission record so presenting the same receipt on
another node cannot resubmit it. The executor keeps unresolved receipts and its
256 most recent terminal results. It returns its durable result when available. For an
unresolved operation it can ask the exact original HTTPS endpoint for status.
This check sends a `HEAD` request with the receipt as `Idempotency-Key` and
`Accept: application/vnd.sinomo.record-receipt.v1+json`. It sends no password,
private field, invoice number or request body. The spent one-use grant stays
spent. Withdrawal of the original permission prevents a new recipient check.

A participating recipient returns HTTP 200, the requested media type, the
same `Idempotency-Key`, and one `Sinomo-Receipt-Outcome` header.
`completed` confirms the operation was processed. `not_applied` confirms the
operation was rejected and that key is closed against later execution. An
ordinary 404, an unsupported lookup, an unreachable executor, or a
mismatching reply leaves the outcome **Unknown**. Use the same ID when asking
the recipient to check its own records. Older audit entries have no verified
recipient receipt.

### Withdraw access when the owner is offline

Prepare a separate enrolled device while the item owner and that device are
available. In **Settings → Credentials**, open the item on its owner, select the
device, verify its enrollment, and choose **Authorize withdrawal device**.
The device receives a private directory of the item's permissions and authority
to withdraw them. Storing or using the credential requires separate approval.
Each item supports one withdrawal device. Authorizing a different device
replaces the previous delegation.

You can also prepare the device from a private terminal on the owner.

```sh
sinomo vault prepare-withdrawal-device "$ITEM" "$DEVICE"
```

Unlock the receiving device for delivery. On it, open **Withdrawal directory**
or run `sinomo vault withdrawals` and verify the item and permissions you expect.
Preparation upgrades an older item's authorization format. Use compatible
vault daemons on the devices that need to serve it and refresh backups after
the change. The directory records the last delivered private descriptions;
the vault checks each selected permit against current cluster authority.

When the owner is unavailable, authenticate on the prepared device, select
the exact use grant or replica, and confirm withdrawal. You can use the same controls from the terminal.

```sh
sinomo vault withdrawals
sinomo vault withdraw "$ITEM" "$PERMIT"
sinomo vault status "$ITEM"
```

Withdrawal takes effect after quorum commits it. A removed replica can still
request an operation from another device if its workload has a separate use
grant. Withdraw that grant as well to stop those requests. **Re-encryption
pending** means the surviving holders still need to publish a fresh encrypted
copy. Transfers using the former recipient set are blocked. **Cleanup pending**
means the removed vault has yet to confirm deletion through the displayed
revision. Its device must reconnect and unlock to acknowledge cleanup.
**Cleanup confirmed** covers the managed vault on that device. Rotate upstream
keys or revoke provider sessions if a lost device may have exposed them.

Use `sinomo vault disable-withdrawal-device "$ITEM"` on the owner to end the
delegation. Keep recovery material separately for the case where all usable
credential copies are lost.

## Vault unlock and recovery

The vault starts locked by default. In **Settings → Credentials**, choose
**Enable device unlock**, or run `sinomo vault configure-unlock` at a private
terminal. The Linux client uses Secret Service, macOS uses the login Keychain,
Windows uses the current user's DPAPI key, and Android uses a device-unlocked
Android Keystore key. Use `sinomo vault device-unlock` for a configured
method. The local passphrase authorizes changes, reveal and export.

To opt a headless Unix node into automatic unlock, select a new private file
in a service-account directory outside the Sinomo data directory.

```sh
sinomo vault configure-unlock --key-file /secure/sinomo/unlock.key --unattended
```

Keep that file accessible only to the daemon account. An unavailable key
leaves the vault locked. Use `sinomo vault disable-unlock` to withdraw consent.
The operator owns the external key file and its removal. Rotate the upstream
credentials if an old replica or its unlock material was exposed.

Create a recovery identity on separate storage and keep its private file safe.
The command prints the public recipient. Export from an enrolled owner node
holding the current encrypted items.

```sh
sinomo vault recovery-key /secure/recovery/vault.agekey
sinomo vault backup /backups/credentials.age "$RECOVERY_RECIPIENT"
```

For a smaller backup, append selected item references. Each archive holds up
to 6 MiB of signed records before encryption. A recovery key protects the
archived credentials independently of device unlock and the local passphrase.
An isolated module's private values also require its own recipient key.
Keep backups current after changes to items, placement and OAuth tokens.

On the replacement device, initialize and enroll the vault. In **Credentials →
Vault settings**, enter the archive path, recovery identity path, and destination
node ID. Choose **Preview restore** to see each credential's name, the exact
reference to retire, and its replacement on that node. Entries already restored
on this device are marked separately. To proceed, enter the local vault
passphrase and choose **Approve restore**.

At the terminal, add `--preview` to inspect the same mappings. Running the
command below displays the review and prompts for `RESTORE` before applying it.

```sh
sinomo vault restore /backups/credentials.age /secure/recovery/vault.agekey "$NEW_NODE_ID"
```

Restore checks the live cluster, target membership, item policy and token
versions. One quorum transaction retires the archived references and publishes
the replacements after the destination has stored them durably. A stale or
revoked source stops the transfer. Retrying a completed transfer on the same
destination returns its original mapping. Select the new references in provider
settings and approve each workload and replica again. Module items require an
approved destination module and retain their ownership. Google Cloud still
authorizes each site operation. If all current copies and usable recovery
material are lost, reconnect the affected provider accounts. A private note
requires a surviving copy or a usable backup.

## Recovery

Start with observation rather than deleting local state:

```sh
sinomo daemon status
sinomo daemon shadow status
sinomo cluster health
sinomo cluster doctor
```

If a node cannot reach any peer because their addresses changed while it was
offline, give it one current address:

```sh
sinomo cluster route-hint <peer-node-id> <host:port>
```

The hint is only a route: the peer is still authenticated on every call and
membership is unchanged. Once the node has caught up, committed cluster state
supplies the peer's published addresses, and a hint for an address the peer
publishes is dropped. Remove a hint with `--remove`.

`cluster repair-members` and `cluster cleanup-legacy-shadow-members` are focused
repair commands. Read their current help, confirm the source peer and data
directory, and preserve a backup before using them. Never create a replacement
cluster identity merely to work around lost quorum; recovery must preserve the
existing authority history or make an explicit leave/migration decision.
