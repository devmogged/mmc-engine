use crate::player::to_wit_permission_level;
use crate::pumpkin::{
    self,
    plugin::permission::{Permission, PermissionChild, PermissionDefault},
};
use pumpkin_wasm_host_common::state::PluginHostState;

impl pumpkin::plugin::permission::Host for PluginHostState {}

pub(crate) fn to_wit_permission(permission: pumpkin_util::permission::Permission) -> Permission {
    Permission {
        node: permission.node,
        description: permission.description,
        default: match permission.default {
            pumpkin_util::permission::PermissionDefault::Deny => PermissionDefault::Deny,
            pumpkin_util::permission::PermissionDefault::Allow => PermissionDefault::Allow,
            pumpkin_util::permission::PermissionDefault::Op(level) => {
                PermissionDefault::Op(to_wit_permission_level(level))
            }
        },
        children: permission
            .children
            .into_iter()
            .map(|(node, value)| PermissionChild { node, value })
            .collect(),
    }
}
