use crate::NodeId;
use sinomo_base::{
    CapabilityName, ClusterMemberRecord, ClusterMemberRole, ClusterMemberState,
    ClusterTransportKind, Id,
};

pub use sinomo_base::DAEMON_MAIN_RUN_CAPABILITY;
pub const DAEMON_SHADOW_SUPERVISE_CAPABILITY: &str = "daemon.shadow.supervise";
/// Allows a current Raft voter to administer replicated cluster membership and
/// identity through the daemon-owned cluster-control routes.
pub const CLUSTER_CONTROL_ADMIN_CAPABILITY: &str = "cluster.control.admin";
/// Allows a cluster member to inspect built-in native Rust module state.
pub const MODULE_NATIVE_RUST_READ_CAPABILITY: &str = "module.native-rust.read";
/// Allows a cluster member to configure built-in native Rust module state on
/// the target node. Enabling a module does not grant host-system permissions.
pub const MODULE_NATIVE_RUST_ADMIN_CAPABILITY: &str = "module.native-rust.admin";
/// Allows a cluster member, subject to node-local remote-management consent,
/// to withdraw a module generation and drain its in-flight work on the target.
pub const MODULE_HOT_UNLOAD_ADMIN_CAPABILITY: &str = "module.hot-unload.admin";
/// Advertised only by main daemons that understand snapshot-bound placement
/// reconciliation jobs and their v1 control-plane namespace.
pub const DFS_PLACEMENT_RECONCILIATION_V1_CAPABILITY: &str = "dfs.placement.reconciliation.v1";
/// Supports complete prepared shard operations and digest-only commits.
/// Every assigned metadata member must support this protocol. Incompatible
/// nodes must upgrade before participating in a shard.
pub const DFS_METADATA_PREPARED_OPERATION_V7_CAPABILITY: &str =
    "dfs.metadata.prepared-operation.v7";
/// Supports current storage generation headers and native Pending/Active admission.
/// This advertises binary support, independently of any particular DATA's readiness.
pub const DFS_METADATA_STORAGE_GENERATION_V1_CAPABILITY: &str =
    "dfs.metadata.storage-generation.v1";
/// Supports shard metadata write sets: the write-set record beside the shard
/// configuration, the durable member epoch fence, epoch-scoped
/// acknowledgement floors and acknowledgement views. A shard switches to the
/// write-set protocol only when every configured member advertises this in
/// its own member record.
///
/// Main implements guarded write-set commit, durable member fencing and
/// follower alignment after takeover. Switching still requires every
/// configured member to advertise the capability.
pub const DFS_METADATA_WRITE_SET_V1_CAPABILITY: &str = "dfs.metadata.write-set.v1";
/// Supports the single-round replicated write commit: a prepared change
/// that names its content holders before they answer, content carried with
/// the prepared change to a write-set member, an acknowledgement given only
/// while the member holds the content it is named for, and a holding
/// confirmation for a named holder outside the write set. A primary uses
/// that exchange only while every DFS metadata member of the cluster
/// advertises this in its own member record.
pub const DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY: &str = "dfs.write.single-round-commit.v1";
/// Supports the holder statement of the single-round write commit: asked for
/// it by the primary's request, a write-set member acknowledges a prepared
/// change that names it a content holder whether or not it holds the content,
/// and its acknowledgement says which. A primary asks only a member that
/// advertises this, and uses the exchange for a write whose content W is 1
/// only while every DFS metadata member of the cluster advertises it.
pub const DFS_WRITE_SINGLE_ROUND_COMMIT_V2_CAPABILITY: &str = "dfs.write.single-round-commit.v2";
pub const DAEMON_MAIN_CLUSTER_ROLE: &str = "daemon-main";
pub const DAEMON_SHADOW_CLUSTER_ROLE: &str = "daemon-shadow";

pub fn shadow_daemon_node_id(main_node_id: &NodeId) -> NodeId {
    NodeId::derived("sinomo.node.shadow", main_node_id.as_str())
}

pub fn main_daemon_capabilities(role: &ClusterMemberRole) -> Vec<CapabilityName> {
    let mut capabilities = vec![
        CapabilityName::new("cluster.message.receive").expect("static capability"),
        CapabilityName::new("cluster.message.send").expect("static capability"),
        CapabilityName::new("cluster.kv.read").expect("static capability"),
        CapabilityName::new("cluster.kv.write").expect("static capability"),
        CapabilityName::new(DAEMON_MAIN_RUN_CAPABILITY).expect("static capability"),
        CapabilityName::new(MODULE_NATIVE_RUST_READ_CAPABILITY).expect("static capability"),
        CapabilityName::new(MODULE_NATIVE_RUST_ADMIN_CAPABILITY).expect("static capability"),
        CapabilityName::new(MODULE_HOT_UNLOAD_ADMIN_CAPABILITY).expect("static capability"),
        CapabilityName::new(DFS_PLACEMENT_RECONCILIATION_V1_CAPABILITY).expect("static capability"),
        CapabilityName::new(DFS_METADATA_STORAGE_GENERATION_V1_CAPABILITY)
            .expect("valid maintained namespace-count capability"),
        CapabilityName::new(DFS_METADATA_PREPARED_OPERATION_V7_CAPABILITY)
            .expect("valid prepared-operation protocol capability"),
        CapabilityName::new(DFS_METADATA_WRITE_SET_V1_CAPABILITY)
            .expect("valid write-set protocol capability"),
        CapabilityName::new(DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY)
            .expect("valid single-round write commit capability"),
        CapabilityName::new(DFS_WRITE_SINGLE_ROUND_COMMIT_V2_CAPABILITY)
            .expect("valid single-round holder statement capability"),
    ];
    if matches!(role, ClusterMemberRole::Voter) {
        capabilities.push(CapabilityName::new("cluster.kv.vote").expect("static capability"));
        capabilities.push(
            CapabilityName::new(CLUSTER_CONTROL_ADMIN_CAPABILITY).expect("static capability"),
        );
    }
    capabilities
}

pub fn apply_cluster_raft_role(
    member: &mut ClusterMemberRecord,
    role: ClusterMemberRole,
    timestamp: time::OffsetDateTime,
) {
    member.role = role.clone();
    member.state = match role {
        ClusterMemberRole::Voter => ClusterMemberState::Voter,
        ClusterMemberRole::Learner => ClusterMemberState::Learner,
        ClusterMemberRole::NonVoting => ClusterMemberState::NonVoting,
    };
    member.capabilities = main_daemon_capabilities(&role);
    member.allowed_capabilities = member.capabilities.clone();
    member.updated_at = timestamp;
}

pub fn shadow_daemon_capabilities() -> Vec<CapabilityName> {
    vec![
        CapabilityName::new("cluster.message.receive").expect("static capability"),
        CapabilityName::new("cluster.message.send").expect("static capability"),
        CapabilityName::new(DAEMON_SHADOW_SUPERVISE_CAPABILITY).expect("static capability"),
    ]
}

pub fn daemon_loopback_endpoint_id(node_id: &NodeId) -> Id {
    Id::derived("sinomo.daemon.endpoint.loopback", node_id.as_str())
}

pub fn daemon_lan_endpoint_id(node_id: &NodeId, address: &str) -> Id {
    Id::derived(
        "sinomo.daemon.endpoint.lan",
        format!("{}\0{address}", node_id.as_str()),
    )
}

pub fn sanitize_endpoint_id_body(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

pub fn cluster_transport_capability_label(transport: &ClusterTransportKind) -> &'static str {
    match transport {
        ClusterTransportKind::InProcess => "cluster.transport.in-process",
        ClusterTransportKind::Loopback => "cluster.transport.loopback",
        ClusterTransportKind::LanTcp => "cluster.transport.lan-tcp",
        ClusterTransportKind::LanQuic => "cluster.transport.lan-quic",
        ClusterTransportKind::Iroh => "cluster.transport.iroh",
        ClusterTransportKind::WebRtc => "cluster.transport.webrtc",
        ClusterTransportKind::TurnRelay => "cluster.transport.turn-relay",
        ClusterTransportKind::HttpsRelay => "cluster.transport.https-relay",
    }
}
