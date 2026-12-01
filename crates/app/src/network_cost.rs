//! 审计第 8 项：Windows 网络计费状态识别。
//!
//! 通过 `INetworkCostManager::GetCost` 读取系统当前连接的成本标志，并归一化为
//! `Metered` / `Unmetered` / `Unknown` 三档。状态未知（未覆盖的标志位或 COM
//! 调用失败）时按普通（非计费）网络处理，保持与原有行为完全一致。

/// 网络计费状态三档分类。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkCostClass {
    /// 按流量计费：固定流量套餐、按量计费、接近 / 超出流量上限或漫游。
    Metered,
    /// 系统明确判定为不计费（`NLM_CONNECTION_COST_UNRESTRICTED`）。
    Unmetered,
    /// 未知：未覆盖的成本标志或查询失败。走当前正常策略（视为非计费）。
    #[default]
    Unknown,
}

impl NetworkCostClass {
    /// 是否按计费网络处理（`Unknown` 不算计费）。
    pub fn is_metered(self) -> bool {
        self == Self::Metered
    }
}

/// `NLM_CONNECTION_COST` 位标志值（netlistmgr.h，windows crate 常量均为 i32）。
const COST_UNRESTRICTED: u32 = 1; // NLM_CONNECTION_COST_UNRESTRICTED
const COST_FIXED: u32 = 2; // NLM_CONNECTION_COST_FIXED
const COST_VARIABLE: u32 = 4; // NLM_CONNECTION_COST_VARIABLE
const COST_OVERDATALIMIT: u32 = 65_536; // NLM_CONNECTION_COST_OVERDATALIMIT
const COST_ROAMING: u32 = 262_144; // NLM_CONNECTION_COST_ROAMING
const COST_APPROACHINGDATALIMIT: u32 = 524_288; // NLM_CONNECTION_COST_APPROACHINGDATALIMIT

/// 这些标志出现即判定为按流量计费。
const COST_METERED_MASK: u32 =
    COST_FIXED | COST_VARIABLE | COST_OVERDATALIMIT | COST_APPROACHINGDATALIMIT | COST_ROAMING;

/// 纯函数：把 `NLM_CONNECTION_COST` 位标志归一化为三档分类。
///
/// - 任一计费标志（FIXED / VARIABLE / APPROACHINGDATALIMIT / OVERDATALIMIT /
///   ROAMING）出现 → `Metered`（计费标志优先，防御异常组合）。
/// - 仅 UNRESTRICTED → `Unmetered`。
/// - 其余（UNKNOWN=0、CONGESTED 或未知标志位）→ `Unknown`。
pub fn classify_cost(cost: u32) -> NetworkCostClass {
    if cost & COST_METERED_MASK != 0 {
        NetworkCostClass::Metered
    } else if cost & COST_UNRESTRICTED != 0 {
        NetworkCostClass::Unmetered
    } else {
        NetworkCostClass::Unknown
    }
}

/// 读取当前系统网络计费状态；任何失败都归一化为 [`NetworkCostClass::Unknown`]。
pub fn query_network_cost_class() -> NetworkCostClass {
    #[cfg(windows)]
    {
        query_network_cost_class_windows().unwrap_or(NetworkCostClass::Unknown)
    }
    #[cfg(not(windows))]
    {
        NetworkCostClass::Unknown
    }
}

/// Windows 宿主查询：COM 初始化沿用仓库既有模式（`print_preview.rs`），
/// 成功首次初始化才配对 `CoUninitialize`；`RPC_E_CHANGED_MODE` 视为已初始化。
#[cfg(windows)]
fn query_network_cost_class_windows() -> Result<NetworkCostClass, windows::core::Error> {
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Networking::NetworkListManager::{INetworkCostManager, NLM_SOCKADDR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
        COINIT_DISABLE_OLE1DDE,
    };
    // NetworkListManager COM 类的 CLSID（DCB00C01-570F-4A9B-8D69-199FDBA5723B），
    // windows crate 未生成 CLSID 常量，这里按文档值内联。
    const CLSID_NETWORK_LIST_MANAGER: windows::core::GUID =
        windows::core::GUID::from_u128(0xdcb00c01_570f_4a9b_8d69_199fdba5723b);

    struct ComInitGuard {
        owns_init: bool,
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.owns_init {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let owns_init = init.is_ok();
        if init.is_err() && init != RPC_E_CHANGED_MODE {
            return Ok(NetworkCostClass::Unknown);
        }
        let _com_guard = ComInitGuard { owns_init };

        let manager: INetworkCostManager =
            CoCreateInstance(&CLSID_NETWORK_LIST_MANAGER, None, CLSCTX_ALL)?;
        // pdestipaddr 传 NULL：查询整机当前连接的成本（而非某个目标地址）。
        let mut cost = 0u32;
        manager.GetCost(&mut cost, std::ptr::null::<NLM_SOCKADDR>())?;
        Ok(classify_cost(cost))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNKNOWN: u32 = 0; // NLM_CONNECTION_COST_UNKNOWN
    const COST_CONGESTED: u32 = 131_072; // NLM_CONNECTION_COST_CONGESTED（未参与判定）

    #[test]
    fn classify_cost_maps_metered_flags() {
        assert_eq!(classify_cost(COST_FIXED), NetworkCostClass::Metered);
        assert_eq!(classify_cost(COST_VARIABLE), NetworkCostClass::Metered);
        assert_eq!(
            classify_cost(COST_APPROACHINGDATALIMIT),
            NetworkCostClass::Metered
        );
        assert_eq!(classify_cost(COST_OVERDATALIMIT), NetworkCostClass::Metered);
        assert_eq!(classify_cost(COST_ROAMING), NetworkCostClass::Metered);
        // 现实中常见组合：固定套餐 + 接近流量上限。
        assert_eq!(
            classify_cost(COST_FIXED | COST_APPROACHINGDATALIMIT),
            NetworkCostClass::Metered
        );
    }

    #[test]
    fn classify_cost_maps_unmetered_flag() {
        assert_eq!(
            classify_cost(COST_UNRESTRICTED),
            NetworkCostClass::Unmetered
        );
    }

    #[test]
    fn classify_cost_maps_unknown_or_uncovered_flags() {
        assert_eq!(classify_cost(UNKNOWN), NetworkCostClass::Unknown);
        // 未参与判定的 CONGESTED 单独出现视为未知。
        assert_eq!(classify_cost(COST_CONGESTED), NetworkCostClass::Unknown);
        // 未知标志位同样归入 Unknown（走当前正常策略）。
        assert_eq!(classify_cost(0x4000_0000), NetworkCostClass::Unknown);
    }
}
