//! Windows Network List Manager + Defender Firewall. No shell, network
//! category changes, broad application exceptions or user-provided paths.
use std::mem::ManuallyDrop;

use ::windows::Networking::Connectivity::{NetworkInformation, NetworkStatusChangedEventHandler};
use ::windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, RPC_E_CHANGED_MODE, VARIANT_FALSE, VARIANT_TRUE,
};
use ::windows::Win32::NetworkManagement::WindowsFirewall::*;
use ::windows::Win32::Networking::NetworkListManager::*;
use ::windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use ::windows::Win32::System::Ole::{
    SafeArrayCreateVector, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound,
    SafeArrayGetUBound, SafeArrayPutElement,
};
use ::windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_ARRAY, VT_VARIANT,
};
use ::windows::core::BSTR;
use anyhow::{Context, Result, ensure};
use if_addrs::IfAddr;

use super::{Network, Policy, Profile, Rules, subnet};

const NAME: &str = "Airhand - LAN (managed)";
const DESCRIPTION: &str = "Airhand LAN sharing (app.airhand.lan.v1)";

pub(super) struct Subscription(i64);

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = NetworkInformation::RemoveNetworkStatusChanged(self.0);
    }
}

pub(super) fn subscribe(changed: std::sync::Arc<tokio::sync::Notify>) -> Option<Subscription> {
    let handler = NetworkStatusChangedEventHandler::new(move |_| {
        changed.notify_one();
        Ok(())
    });
    NetworkInformation::NetworkStatusChanged(&handler)
        .ok()
        .map(Subscription)
}

struct Com(bool);

impl Com {
    fn enter() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr != RPC_E_CHANGED_MODE {
            hr.ok()?;
        }
        Ok(Self(hr.is_ok()))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn policy() -> Result<INetFwPolicy2> {
    Ok(unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }?)
}

impl Profile {
    fn mask(self) -> NET_FW_PROFILE_TYPE2 {
        match self {
            Self::Public => NET_FW_PROFILE2_PUBLIC,
            Self::Private => NET_FW_PROFILE2_PRIVATE,
            Self::Domain => NET_FW_PROFILE2_DOMAIN,
        }
    }
}

fn networks() -> Result<Vec<Network>> {
    let _com = Com::enter()?;
    let fw = policy()?;
    let adapters = if_addrs::get_if_addrs()?;
    let mut networks = Vec::new();
    // All COM references stay in this apartment. NLM can report multiple
    // profiles at once: map each connection to its *own* adapter.
    unsafe {
        let nlm: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
        let connections = nlm.GetNetworkConnections()?;
        loop {
            let mut item = [None];
            connections.Next(&mut item, None)?;
            let [Some(connection)] = item else { break };
            if !connection.IsConnected()?.as_bool() {
                continue;
            }
            let adapter = format!("{{{:?}}}", connection.GetAdapterId()?);
            let network = connection.GetNetwork()?;
            let profile = match network.GetCategory()? {
                NLM_NETWORK_CATEGORY_PUBLIC => Profile::Public,
                NLM_NETWORK_CATEGORY_PRIVATE => Profile::Private,
                NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED => Profile::Domain,
                _ => continue,
            };
            let mask = profile.mask();
            let policy = if !fw.get_FirewallEnabled(mask)?.as_bool() {
                Policy::Disabled
            } else if fw.get_BlockAllInboundTraffic(mask)?.as_bool()
                || fw.LocalPolicyModifyState()? != NET_FW_MODIFY_STATE_OK
            {
                Policy::Restricted
            } else {
                Policy::Enabled
            };
            let identity = format!(
                "{adapter}/{:?}/{:?}",
                network.GetNetworkId()?,
                connection.GetConnectionId()?
            );
            for iface in &adapters {
                if !iface.is_oper_up()
                    || iface.is_p2p()
                    || iface.name.is_empty()
                    || !iface.adapter_name.eq_ignore_ascii_case(&adapter)
                {
                    continue;
                }
                let prefix = match &iface.addr {
                    IfAddr::V4(v) => v.prefixlen,
                    IfAddr::V6(v) => v.prefixlen,
                };
                let Some(subnet) = subnet(iface.ip(), prefix) else {
                    continue;
                };
                networks.push(Network {
                    identity: identity.clone(),
                    name: network.GetName()?.to_string(),
                    interface: iface.name.clone(),
                    ip: iface.ip(),
                    subnet,
                    profile,
                    policy,
                });
            }
        }
    }
    // A socket address alone cannot identify one of two overlapping NICs.
    networks.sort_by_key(|n| n.ip);
    let mut unique = Vec::new();
    for group in networks.chunk_by(|a, b| a.ip == b.ip) {
        if let [network] = group {
            unique.push(network.clone());
        }
    }
    Ok(unique)
}

fn executable() -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(exe
        .to_str()
        .context("invalid host executable path")?
        .to_owned())
}

/// INetFwRule::Interfaces needs SAFEARRAY(VARIANT), not SAFEARRAY(BSTR).
fn interfaces(alias: &str) -> Result<VARIANT> {
    let name = VARIANT::from(alias);
    // SAFETY: VARIANT owns the new SAFEARRAY immediately, including on
    // error. SafeArrayPutElement copies the single BSTR variant.
    unsafe {
        let array = SafeArrayCreateVector(VT_VARIANT, 0, 1);
        ensure!(!array.is_null(), "cannot allocate firewall interface array");
        let value = VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_ARRAY | VT_VARIANT,
                    Anonymous: VARIANT_0_0_0 { parray: array },
                    ..Default::default()
                }),
            },
        };
        SafeArrayPutElement(array, &0, std::ptr::from_ref(&name).cast())?;
        Ok(value)
    }
}

fn single_interface(value: &VARIANT, expected: &str) -> Result<bool> {
    if value.vt() != VT_ARRAY | VT_VARIANT {
        return Ok(false);
    }
    // SAFETY: the discriminant above selects parray. GetElement copies the
    // VARIANT into a fresh, empty value and leaves the array's owner intact.
    unsafe {
        let array = value.Anonymous.Anonymous.Anonymous.parray;
        if array.is_null() || SafeArrayGetDim(array) != 1 {
            return Ok(false);
        }
        let index = SafeArrayGetLBound(array, 1)?;
        if SafeArrayGetUBound(array, 1)? != index {
            return Ok(false);
        }
        let mut item = VARIANT::default();
        SafeArrayGetElement(array, &index, std::ptr::from_mut(&mut item).cast())?;
        Ok(BSTR::try_from(&item)? == expected)
    }
}

/// Configure every restriction before publishing the rule. In particular
/// neither a bad prefix nor an unsupported interface may widen its scope.
fn rule(network: &Network, port: u16) -> Result<INetFwRule> {
    ensure!(
        port != 0 && network.policy == Policy::Enabled,
        "invalid LAN rule"
    );
    unsafe {
        let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        rule.SetName(&NAME.into())?;
        rule.SetDescription(&DESCRIPTION.into())?;
        rule.SetApplicationName(&executable()?.into())?;
        rule.SetDirection(NET_FW_RULE_DIR_IN)?;
        rule.SetProtocol(NET_FW_IP_PROTOCOL_UDP.0)?;
        rule.SetLocalPorts(&port.to_string().into())?;
        rule.SetLocalAddresses(&network.ip.to_string().into())?;
        rule.SetRemoteAddresses(&network.subnet.as_str().into())?;
        rule.SetProfiles(network.profile.mask().0)?;
        rule.SetInterfaces(&interfaces(&network.interface)?)?;
        rule.SetEdgeTraversal(VARIANT_FALSE)?;
        rule.SetAction(NET_FW_ACTION_ALLOW)?;
        rule.SetEnabled(VARIANT_TRUE)?;
        Ok(rule)
    }
}

fn owned(rules: &INetFwRules) -> Result<Option<INetFwRule>> {
    unsafe {
        let existing = match rules.Item(&NAME.into()) {
            Ok(rule) => rule,
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            existing.Description()? == DESCRIPTION
                && existing
                    .ApplicationName()?
                    .to_string()
                    .eq_ignore_ascii_case(&executable()?)
                && existing.Direction()? == NET_FW_RULE_DIR_IN
                && existing.Action()? == NET_FW_ACTION_ALLOW
                && existing.Protocol()? == NET_FW_IP_PROTOCOL_UDP.0,
            "firewall rule name belongs to another application or installation"
        );
        Ok(Some(existing))
    }
}

fn matches_rule(actual: &INetFwRule, expected: &INetFwRule, alias: &str) -> Result<bool> {
    unsafe {
        Ok(actual.Enabled()?.as_bool()
            && !actual.EdgeTraversal()?.as_bool()
            && actual.Profiles()? == expected.Profiles()?
            && actual.LocalPorts()? == expected.LocalPorts()?
            && actual.LocalAddresses()? == expected.LocalAddresses()?
            && actual.RemoteAddresses()? == expected.RemoteAddresses()?
            && single_interface(&actual.Interfaces()?, alias)?)
    }
}

pub(super) struct Firewall;

impl Rules for Firewall {
    fn networks(&self) -> Result<Vec<Network>> {
        networks()
    }

    fn install(&mut self, network: &Network, port: u16) -> Result<()> {
        // A standalone --agent invocation is not an installed host.
        ensure!(
            crate::winsvc::installed_here(),
            "not the registered host service"
        );
        let _com = Com::enter()?;
        let rules = unsafe { policy()?.Rules()? };
        ensure!(owned(&rules)?.is_none(), "LAN rule already exists");
        let new = rule(network, port)?;
        unsafe { rules.Add(&new)? };
        let actual = owned(&rules)?.context("Windows did not save the LAN rule")?;
        ensure!(
            matches_rule(&actual, &new, &network.interface)? && networks()?.contains(network),
            "Windows network or LAN rule scope changed"
        );
        Ok(())
    }

    fn present(&self, network: &Network, port: u16) -> Result<bool> {
        let _com = Com::enter()?;
        let rules = unsafe { policy()?.Rules()? };
        let Some(actual) = owned(&rules)? else {
            return Ok(false);
        };
        matches_rule(&actual, &rule(network, port)?, &network.interface)
    }

    fn remove(&mut self) -> Result<()> {
        let _com = Com::enter()?;
        let rules = unsafe { policy()?.Rules()? };
        if owned(&rules)?.is_some() {
            unsafe { rules.Remove(&NAME.into())? };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_private_are_distinct_single_profiles() {
        assert_eq!(Profile::Public.mask(), NET_FW_PROFILE2_PUBLIC);
        assert_eq!(Profile::Private.mask(), NET_FW_PROFILE2_PRIVATE);
        assert_eq!(Profile::Domain.mask(), NET_FW_PROFILE2_DOMAIN);
    }

    /// Read the actual adapter(s) and construct detached COM rule objects.
    /// No administrator rights, no Add/Remove, no live policy changes.
    #[test]
    #[ignore = "requires a connected Windows LAN and Firewall service"]
    fn check_local_adapters_and_detached_rules() -> Result<()> {
        let connected = networks()?;
        ensure!(!connected.is_empty(), "no LAN profiles");
        assert_eq!(connected, networks()?);
        let _com = Com::enter()?;
        let rules = unsafe { policy()?.Rules()? };
        let _ = owned(&rules)?;
        for mut network in connected {
            println!(
                "{}: {} {:?} {:?}",
                network.interface, network.ip, network.profile, network.policy
            );
            network.policy = Policy::Enabled;
            for profile in [Profile::Public, Profile::Private] {
                network.profile = profile;
                let detached = rule(&network, 4434)?;
                assert!(matches_rule(&detached, &detached, &network.interface)?);
                assert!(!matches_rule(&detached, &detached, "another adapter")?);
                unsafe {
                    assert_eq!(detached.ApplicationName()?.to_string(), executable()?);
                    assert_eq!(detached.Protocol()?, NET_FW_IP_PROTOCOL_UDP.0);
                    assert_eq!(detached.Profiles()?, profile.mask().0);
                    assert_eq!(detached.Direction()?, NET_FW_RULE_DIR_IN);
                    assert_eq!(detached.Action()?, NET_FW_ACTION_ALLOW);
                    assert!(detached.Enabled()?.as_bool());
                    assert!(!detached.EdgeTraversal()?.as_bool());
                    assert_eq!(detached.LocalPorts()?.to_string(), "4434");
                    assert_ne!(detached.LocalAddresses()?.to_string(), "*");
                    assert_ne!(detached.RemoteAddresses()?.to_string(), "*");
                    assert_eq!(detached.Interfaces()?.vt(), VT_ARRAY | VT_VARIANT);
                }
            }
        }
        Ok(())
    }
}
