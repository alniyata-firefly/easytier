use sea_orm_migration::prelude::*;

mod m20241029_000001_init;
mod m20260403_000002_scope_network_config_unique;
mod m20260421_000003_add_network_config_source;
mod m20260514_000004_rename_web_config_source;
mod m20260619_000005_managed_config_revisions;
mod m20260920_000007_device_registry;
mod m20260920_000009_central_network_intent;

mod m20261001_000010_member_ip_allocation;
mod m20261012_000011_device_access_tokens;
mod m20261012_000012_purge_revoked_device_access_tokens;
mod m20261014_000013_prefer_ipv6;
mod m20261015_000014_network_transport;
mod m20261016_000015_device_rebind_requests;
mod m20261017_000016_management_connection_events;
mod m20261218_000017_gateway_listeners;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20241029_000001_init::Migration),
            Box::new(m20260403_000002_scope_network_config_unique::Migration),
            Box::new(m20260421_000003_add_network_config_source::Migration),
            Box::new(m20260514_000004_rename_web_config_source::Migration),
            Box::new(m20260619_000005_managed_config_revisions::Migration),
            Box::new(m20260920_000007_device_registry::Migration),
            Box::new(m20260920_000009_central_network_intent::Migration),
            Box::new(m20261001_000010_member_ip_allocation::Migration),
            Box::new(m20261012_000011_device_access_tokens::Migration),
            Box::new(m20261012_000012_purge_revoked_device_access_tokens::Migration),
            Box::new(m20261014_000013_prefer_ipv6::Migration),
            Box::new(m20261015_000014_network_transport::Migration),
            Box::new(m20261016_000015_device_rebind_requests::Migration),
            Box::new(m20261017_000016_management_connection_events::Migration),
            Box::new(m20261218_000017_gateway_listeners::Migration),
        ]
    }
}
