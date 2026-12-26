#[allow(clippy::wildcard_imports)]
use super::*;
use crate::net::java::pending::CONFIGURATION_EXTENSION_PING;
use pumpkin_protocol::java::client::config::{CConfigPing, CPluginMessage};
use pumpkin_util::version::JavaMinecraftVersion;

impl PendingConnection {
    pub async fn handle_login_acknowledged(
        &mut self,
        server: &Server,
    ) -> Option<PacketHandlerResult> {
        debug!("Handling login acknowledgement");
        // Only valid once `CLoginSuccess` went out. Without this the claimed
        // profile from `SLoginStart` reaches the config phase, and from there the
        // play phase, without ever being authenticated.
        if !self.login_success_sent {
            self.kick(TextComponent::text("Unexpected login acknowledgement"))
                .await;
            return Some(PacketHandlerResult::Stop);
        }
        if let Some(compression) = self.requested_compression.take() {
            self.set_compression(&compression);
        }
        self.connection_state.store(ConnectionState::Config);
        if self.version.load() != CURRENT_MC_VERSION
            && let Some(reason) = self.missing_extension_reason(server)
        {
            self.kick(TextComponent::text(reason)).await;
            return Some(PacketHandlerResult::Stop);
        }
        self.send_packet_now(&server.get_branding()).await;

        if server.advanced_config.server_links.enabled {
            let mut links: Vec<Link> = Vec::new();

            let bug_report = &server.advanced_config.server_links.bug_report;
            if !bug_report.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::BugReport), bug_report));
            }

            let support = &server.advanced_config.server_links.support;
            if !support.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Support), support));
            }

            let status = &server.advanced_config.server_links.status;
            if !status.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Status), status));
            }

            let feedback = &server.advanced_config.server_links.feedback;
            if !feedback.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Feedback), feedback));
            }

            let community = &server.advanced_config.server_links.community;
            if !community.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Community), community));
            }

            let website = &server.advanced_config.server_links.website;
            if !website.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Website), website));
            }

            let forums = &server.advanced_config.server_links.forums;
            if !forums.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Forums), forums));
            }

            let news = &server.advanced_config.server_links.news;
            if !news.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::News), news));
            }

            let announcements = &server.advanced_config.server_links.announcements;
            if !announcements.is_empty() {
                links.push(Link::new(
                    Label::BuiltIn(LinkType::Announcements),
                    announcements,
                ));
            }

            for (key, value) in &server.advanced_config.server_links.custom {
                links.push(Link::new(
                    Label::TextComponent(TextComponent::text(key.clone()).into()),
                    value,
                ));
            }

            self.send_packet_now(&CConfigServerLinks::new(&links)).await;
        }

        if self.version.load() == CURRENT_MC_VERSION
            && let Some(extension) = server.java_configuration_extension.get()
        {
            self.waiting_for_extension = true;
            self.send_packet_now(&CPluginMessage::new(extension.channel, &[]))
                .await;
            // Stock clients ignore the channel but answer the ping in packet order.
            self.send_packet_now(&CConfigPing::new(CONFIGURATION_EXTENSION_PING))
                .await;
        } else {
            self.offer_initial_resource_pack(server).await;
        }
        debug!("login acknowledged");
        None
    }

    pub(crate) async fn offer_initial_resource_pack(&mut self, server: &Server) {
        let resource_config = &server.advanced_config.resource_pack.java;
        if resource_config.enabled {
            let host = self.server_address.split('\0').next().unwrap_or_default();
            let host = match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V6(ip)) => format!("[{ip}]"),
                Ok(ip) => ip.to_string(),
                Err(_)
                    if !host.is_empty()
                        && host
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-')) =>
                {
                    host.to_owned()
                }
                Err(_) => String::from("localhost"),
            };
            let url = resource_config.url.replace("{host}", &host);
            let uuid = Uuid::new_v3(&uuid::Uuid::NAMESPACE_DNS, url.as_bytes());
            self.reset_configuration_pack_transfer();
            self.pending_pack = Some(uuid);
            let resource_pack = CConfigAddResourcePack::new(
                &uuid,
                &url,
                &resource_config.sha1,
                resource_config.force,
                if resource_config.prompt_message.is_empty() {
                    None
                } else {
                    Some(TextComponent::text(resource_config.prompt_message.clone()))
                },
            );

            self.send_packet_now(&resource_pack).await;
        } else {
            self.start_known_packs(server).await;
        }
    }

    /// Starts the known packs exchange. Clients before 1.20.5 have no known packs, so
    /// the registries follow right away.
    pub async fn start_known_packs(&mut self, server: &Server) {
        if std::mem::replace(&mut self.known_packs_started, true) {
            return;
        }
        if self.version.load() >= JavaMinecraftVersion::V_1_20_5 {
            self.send_known_packs(server).await;
        } else {
            let features = server.get_enabled_features();
            self.send_packet_now(&CFeatureFlags::new(&features)).await;
            self.handle_known_packs(server, false).await;
        }
    }

    pub async fn send_known_packs(&mut self, server: &Server) {
        let features = server.get_enabled_features();
        self.send_packet_now(&CFeatureFlags::new(&features)).await;
        let version_str = CURRENT_MC_VERSION.to_string();
        let loaded_packs = server.datapack_manager.get_loaded_packs();
        let known_packs = server.get_known_packs(&version_str, &loaded_packs);
        self.awaiting_known_packs = true;
        self.send_packet_now(&CKnownPacks::new(&known_packs)).await;
    }
}
