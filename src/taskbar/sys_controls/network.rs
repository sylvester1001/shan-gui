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
        INetworkListManager, NLM_CONNECTIVITY_DISCONNECTED, NLM_CONNECTIVITY_IPV4_INTERNET,
        NLM_CONNECTIVITY_IPV6_INTERNET, NetworkListManager,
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

pub(super) fn read_network_state() -> NetworkState {
    let internet_bits = NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0;
    let conn = unsafe {
        CoCreateInstance::<_, INetworkListManager>(&NetworkListManager, None, CLSCTX_ALL)
            .ok()
            .and_then(|mgr| mgr.GetConnectivity().ok())
    };
    let Some(conn) = conn else {
        return NetworkState::Offline;
    };
    if conn == NLM_CONNECTIVITY_DISCONNECTED {
        return NetworkState::Offline;
    }
    if (conn.0 & internet_bits) == 0 {
        return NetworkState::Limited;
    }

    // Online: check whether an active 802.11 Wi-Fi adapter is up without wired Ethernet.
    let (has_wired, has_wifi) = active_adapter_kinds();
    if has_wifi && !has_wired {
        NetworkState::Wifi
    } else {
        NetworkState::Ethernet
    }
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
