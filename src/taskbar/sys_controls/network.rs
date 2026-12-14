//! Windows network connectivity (`INetworkListManager`) and active Ethernet/Wi-Fi adapter probing.

use windows::Win32::{
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
            IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::NetworkListManager::{
        INetwork, INetworkListManager, NLM_CONNECTIVITY_DISCONNECTED,
        NLM_CONNECTIVITY_IPV4_INTERNET, NLM_CONNECTIVITY_IPV4_LOCALNETWORK,
        NLM_CONNECTIVITY_IPV6_INTERNET, NLM_CONNECTIVITY_IPV6_LOCALNETWORK,
        NLM_ENUM_NETWORK_CONNECTED, NetworkListManager,
    },
    System::Com::{CLSCTX_ALL, CoCreateInstance},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkState {
    Offline,
    Limited,
    Wifi,
    Ethernet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkEntryStatus {
    Internet,
    LocalConnected,
    NoInternet,
}

impl NetworkEntryStatus {
    fn sort_rank(self) -> u8 {
        match self {
            Self::Internet => 0,
            Self::LocalConnected => 1,
            Self::NoInternet => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Internet => "Internet 访问",
            Self::LocalConnected => "已连接",
            Self::NoInternet => "无法访问 Internet",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedNetwork {
    pub name: String,
    pub status: NetworkEntryStatus,
}

pub(super) fn read_network_snapshot() -> (NetworkState, Vec<ConnectedNetwork>) {
    let internet_bits = NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0;
    let local_bits = NLM_CONNECTIVITY_IPV4_LOCALNETWORK.0 | NLM_CONNECTIVITY_IPV6_LOCALNETWORK.0;

    let mgr = unsafe {
        CoCreateInstance::<_, INetworkListManager>(&NetworkListManager, None, CLSCTX_ALL).ok()
    };
    let Some(mgr) = mgr else {
        return (NetworkState::Offline, Vec::new());
    };

    let entries = read_connected_networks(&mgr, internet_bits, local_bits);

    let conn = unsafe { mgr.GetConnectivity().ok() };
    let Some(conn) = conn else {
        return (NetworkState::Offline, entries);
    };
    if conn == NLM_CONNECTIVITY_DISCONNECTED {
        return (NetworkState::Offline, entries);
    }
    if (conn.0 & internet_bits) == 0 {
        return (NetworkState::Limited, entries);
    }

    // Online: check whether an active 802.11 Wi-Fi adapter is up without wired Ethernet.
    let (has_wired, has_wifi) = active_adapter_kinds();
    let state = if has_wifi && !has_wired {
        NetworkState::Wifi
    } else {
        NetworkState::Ethernet
    };
    (state, entries)
}

fn read_connected_networks(
    mgr: &INetworkListManager,
    internet_bits: i32,
    local_bits: i32,
) -> Vec<ConnectedNetwork> {
    let Ok(enumerator) = (unsafe { mgr.GetNetworks(NLM_ENUM_NETWORK_CONNECTED) }) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    loop {
        let mut batch: [Option<INetwork>; 1] = [None];
        let mut fetched = 0u32;
        let hr = unsafe { enumerator.Next(&mut batch, Some(&mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(net) = batch[0].take() else {
            break;
        };
        let name = unsafe { net.GetName() }
            .ok()
            .map(|b| b.to_string().trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(name) = name else {
            continue;
        };
        let conn = unsafe { net.GetConnectivity() }.unwrap_or(NLM_CONNECTIVITY_DISCONNECTED);
        let status = if (conn.0 & internet_bits) != 0 {
            NetworkEntryStatus::Internet
        } else if (conn.0 & local_bits) != 0 {
            NetworkEntryStatus::LocalConnected
        } else {
            NetworkEntryStatus::NoInternet
        };
        entries.push(ConnectedNetwork { name, status });
    }
    entries.sort_by_key(|e| e.status.sort_rank());
    entries
}

fn active_adapter_kinds() -> (bool, bool) {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buf = vec![0u8; size as usize];

    for _ in 0..2 {
        let rc = unsafe {
            GetAdaptersAddresses(
                0,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
        if rc == 0 {
            let mut has_wired = false;
            let mut has_wifi = false;
            let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
            while !ptr.is_null() {
                let adapter = unsafe { &*ptr };
                if adapter.OperStatus == IfOperStatusUp {
                    if adapter.IfType == IF_TYPE_ETHERNET_CSMACD {
                        has_wired = true;
                    } else if adapter.IfType == IF_TYPE_IEEE80211 {
                        has_wifi = true;
                    }
                }
                ptr = adapter.Next;
            }
            return (has_wired, has_wifi);
        }
        // ERROR_BUFFER_OVERFLOW = 111
        if rc != 111 || size == 0 {
            break;
        }
        buf.resize(size as usize, 0);
    }
    (false, false)
}
