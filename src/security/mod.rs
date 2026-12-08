pub mod ssrf;
pub mod whitelist;

use std::fmt;
use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::config::Config;
use whitelist::Whitelist;

/// Request-time security policy derived from the current configuration.
#[derive(Clone, Debug)]
pub struct SecurityPolicy {
    pub whitelist: Whitelist,
    pub allow_private_network: bool,
    pub allowed_ports: Vec<u16>,
    pub verify_upstream_tls: bool,
}

impl SecurityPolicy {
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            whitelist: Whitelist::new(
                config.security.whitelist.enabled,
                &config.security.whitelist.targets,
            )?,
            allow_private_network: config.security.allow_private_network,
            allowed_ports: config.security.allowed_ports.clone(),
            verify_upstream_tls: config.security.verify_upstream_tls,
        })
    }

    pub fn allows_port(&self, port: u16) -> bool {
        self.allowed_ports.contains(&port)
    }

    /// Enforce the port policy and whitelist. DNS/IP checks happen later, once
    /// the destination has been resolved.
    pub fn authorize(&self, host: &str, port: u16) -> Result<(), SecurityError> {
        if !self.allows_port(port) {
            return Err(SecurityError::PortNotAllowed(port));
        }
        if !self.whitelist.allows(host, port) {
            return Err(SecurityError::NotWhitelisted {
                host: host.to_string(),
                port,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecurityError {
    PortNotAllowed(u16),
    NotWhitelisted { host: String, port: u16 },
}

impl fmt::Display for SecurityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PortNotAllowed(port) => {
                write!(f, "upstream port {port} is not in security.allowed_ports")
            }
            Self::NotWhitelisted { host, port } => {
                write!(f, "target {host}:{port} is not in the whitelist")
            }
        }
    }
}

impl std::error::Error for SecurityError {}

/// Atomically replaceable security policy for hot reload.
#[derive(Debug)]
pub struct SecurityStore {
    current: ArcSwap<SecurityPolicy>,
}

impl SecurityStore {
    pub fn new(policy: SecurityPolicy) -> Arc<Self> {
        Arc::new(Self {
            current: ArcSwap::from_pointee(policy),
        })
    }

    pub fn current(&self) -> Arc<SecurityPolicy> {
        self.current.load_full()
    }

    pub fn replace(&self, policy: SecurityPolicy) -> Arc<SecurityPolicy> {
        self.current.swap(Arc::new(policy))
    }
}
