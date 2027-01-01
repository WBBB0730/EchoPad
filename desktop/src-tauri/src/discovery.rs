//! 在局域网里广播电脑端（docs/prd/pairing.md）：电脑的地址变了以后，手机端按电脑端标识找到它的新地址。
//! 找到的地址仍要通过证书校验（ADR-0014），冒充的广播拿不到设备密钥。

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
};

use anyhow::Result;
use mdns_sd::{DaemonEvent, IfKind, ServiceDaemon, ServiceInfo};
use netdev::{Interface, interface::types::InterfaceType};

/// 手机端按这个服务类型查找电脑端。
const SERVICE_TYPE: &str = "_echopad._tcp.local.";

/// 手机端按附加信息里的这一项找到电脑端标识。
const DESKTOP_ID_KEY: &str = "id";

/// 多久检查一次本机地址。电脑换了地址后，手机端要等到新地址广播出去才能连上，所以检查得勤一些（默认 5 秒）。
const ADDRESS_CHECK_INTERVAL_SECS: u32 = 1;

/// 开始广播。服务实例名是电脑名，电脑端标识放在附加信息里；地址由 mdns-sd 跟随本机网络自动更新，
/// 新地址会立即广播出去，并让手机端丢掉旧地址。只在局域网接口上广播 IPv4 地址，因为连接服务只监听 IPv4。
pub fn advertise(desktop_name: &str, desktop_id: &str, port: u16) -> Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new()?;
    daemon.disable_interface(vec![IfKind::IPv6, IfKind::LoopbackV4])?;
    daemon.set_ip_check_interval(ADDRESS_CHECK_INTERVAL_SECS)?;
    let host_name = format!("echopad-{desktop_id}.local.");
    let properties = HashMap::from([(DESKTOP_ID_KEY.to_owned(), desktop_id.to_owned())]);
    let service = ServiceInfo::new(SERVICE_TYPE, desktop_name, &host_name, "", port, properties)?.enable_addr_auto();
    daemon.register(service)?;
    Ok(daemon)
}

/// 本机在局域网里的 IPv4 地址，写进配对码；没有局域网时为 `None`。
pub fn lan_address() -> Option<IpAddr> {
    pick_lan_address(netdev::interfaces())
}

/// 优先取有网关的网卡：虚拟机、WSL 建的虚拟网卡看起来和真网卡一样，但没有网关，手机连不到它们的地址。
/// 都没有网关时（例如电脑自己开的热点）取第一块。
fn pick_lan_address(interfaces: impl IntoIterator<Item = Interface>) -> Option<IpAddr> {
    interfaces
        .into_iter()
        .filter_map(|interface| Some((interface.gateway.is_none(), lan_ipv4(&interface)?)))
        .min_by_key(|(without_gateway, _)| *without_gateway)
        .map(|(_, address)| address.into())
}

/// 正在工作的局域网网卡的地址。不算回环和自分配的链路本地地址，也不算代理、VPN 建的虚拟网卡（例如代理软件的
/// 198.18.0.1）：macOS 上它们是点对点网卡，Windows 上是隧道或者厂商自定义的虚拟网卡。
fn lan_ipv4(interface: &Interface) -> Option<Ipv4Addr> {
    let vpn = interface.is_point_to_point()
        || matches!(interface.if_type, InterfaceType::Tunnel | InterfaceType::ProprietaryVirtual);
    if !interface.is_running() || interface.is_loopback() || vpn {
        return None;
    }
    interface.ipv4_addrs().into_iter().find(|address| !address.is_link_local())
}

/// 本机的地址增减时调用 `on_change`，例如电脑换了 Wi-Fi 或重新分配了 IP。
pub async fn watch_addresses(daemon: &ServiceDaemon, on_change: impl Fn()) -> Result<()> {
    let events = daemon.monitor()?;
    while let Ok(event) = events.recv_async().await {
        if matches!(event, DaemonEvent::IpAdd(_) | DaemonEvent::IpDel(_)) {
            on_change();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use netdev::{NetworkDevice, interface::flags};

    use super::*;

    const UP: u32 = flags::IFF_UP as u32;
    #[cfg(unix)]
    const RUNNING: u32 = UP | flags::IFF_RUNNING as u32;
    #[cfg(windows)]
    const RUNNING: u32 = UP;

    fn interface(ip: [u8; 4], if_type: InterfaceType, flags: u32) -> Interface {
        Interface { ipv4: vec![format!("{}/24", Ipv4Addr::from(ip)).parse().unwrap()], if_type, flags, ..Interface::dummy() }
    }

    fn with_gateway(interface: Interface) -> Interface {
        Interface { gateway: Some(NetworkDevice::new()), ..interface }
    }

    #[test]
    fn only_working_lan_interfaces_count() {
        let ethernet = InterfaceType::Ethernet;
        let lan = interface([192, 168, 76, 2], ethernet, RUNNING);
        assert_eq!(lan_ipv4(&lan), Some(Ipv4Addr::new(192, 168, 76, 2)));

        // 代理软件的虚拟网卡，依次是 macOS 上和 Windows 上的样子。
        assert_eq!(lan_ipv4(&interface([198, 18, 0, 1], InterfaceType::Tunnel, RUNNING | flags::IFF_POINTOPOINT as u32)), None);
        assert_eq!(lan_ipv4(&interface([198, 18, 0, 1], InterfaceType::ProprietaryVirtual, RUNNING)), None);
        assert_eq!(lan_ipv4(&interface([127, 0, 0, 1], InterfaceType::Loopback, RUNNING | flags::IFF_LOOPBACK as u32)), None);
        assert_eq!(lan_ipv4(&interface([169, 254, 3, 7], ethernet, RUNNING)), None);
        assert_eq!(lan_ipv4(&interface([192, 168, 1, 5], ethernet, 0)), None);
    }

    #[test]
    fn an_interface_with_a_gateway_is_preferred() {
        let virtual_machine = interface([192, 168, 56, 1], InterfaceType::Ethernet, RUNNING);
        let wifi = with_gateway(interface([192, 168, 31, 32], InterfaceType::Wireless80211, RUNNING));
        // 代理软件的虚拟网卡也可能带网关。
        let proxy = with_gateway(interface([198, 18, 0, 1], InterfaceType::ProprietaryVirtual, RUNNING));

        let picked = pick_lan_address([proxy.clone(), virtual_machine.clone(), wifi]);
        assert_eq!(picked, Some(IpAddr::from([192, 168, 31, 32])));
        assert_eq!(pick_lan_address([proxy.clone(), virtual_machine]), Some(IpAddr::from([192, 168, 56, 1])));
        assert_eq!(pick_lan_address([proxy]), None);
    }
}
