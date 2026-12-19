use crate::state::PluginHostState;
use crate::{
    events::{CleanupEvent, ToFromWasmEvent, consume_text_component},
    generated_packets,
    pumpkin::plugin::event::{
        BedrockConnectionPacketReceivedEvent as BedrockConnectionPacketReceivedEventData,
        BedrockConnectionPacketSentEvent as BedrockConnectionPacketSentEventData,
        ClientboundPacket,
        JavaConnectionPacketReceivedEvent as JavaConnectionPacketReceivedEventData,
        JavaConnectionPacketSentEvent as JavaConnectionPacketSentEventData, JavaConnectionState,
        MapInitializeEvent as MapInitializeEventData,
        PacketReceivedEvent as PacketReceivedEventData, PacketSentEvent as PacketSentEventData,
        PluginDisableEvent as PluginDisableEventData, PluginEnableEvent as PluginEnableEventData,
        RawPacket, ServerBroadcastEvent as ServerBroadcastEventData,
        ServerCommandEvent as ServerCommandEventData, ServerListPingAddress,
        ServerListPingEvent as ServerListPingEventData, ServerLoadEvent as ServerLoadEventData,
        ServerLoadType, ServerTickEndEvent as ServerTickEndEventData,
        ServerTickStartEvent as ServerTickStartEventData, ServerboundPacket,
        ServiceRegisterEvent as ServiceRegisterEventData,
        ServiceUnregisterEvent as ServiceUnregisterEventData,
        TabCompleteEvent as TabCompleteEventData,
    },
};
use pumpkin_core::net::ClientPlatform;
use pumpkin_core::plugin::server::{
    list_ping::ServerListPingEvent,
    map_initialize::MapInitializeEvent,
    packet::{
        BedrockConnectionPacketReceivedEvent, BedrockConnectionPacketSentEvent,
        JavaConnectionPacketReceivedEvent, JavaConnectionPacketSentEvent, PacketReceivedEvent,
        PacketSentEvent,
    },
    plugin_disable::PluginDisableEvent,
    plugin_enable::PluginEnableEvent,
    server_broadcast::ServerBroadcastEvent,
    server_command::ServerCommandEvent,
    server_load::{LoadType, ServerLoadEvent},
    server_tick_end::ServerTickEndEvent,
    server_tick_start::ServerTickStartEvent,
    service_register::ServiceRegisterEvent,
    service_unregister::ServiceUnregisterEvent,
    tab_complete::TabCompleteEvent,
};
use pumpkin_protocol::ConnectionState as ProtoConnectionState;

impl ToFromWasmEvent for PacketReceivedEvent {
    type Wit = PacketReceivedEventData;

    fn to_wasm_event(&self, state: &mut PluginHostState) -> Self::Wit {
        let player_res = state
            .add(self.player.clone())
            .expect("failed to add player resource");

        let packet = match self.player.client.as_ref() {
            // Typed view is 26.3
            // for older clients only valid after the multiversion plugin ran.
            ClientPlatform::Java(_) => generated_packets::deserialize_java_serverbound_packet(
                ProtoConnectionState::Play,
                self.packet_id,
                &self.payload,
                pumpkin_data::packet::CURRENT_MC_VERSION,
            )
            .map_or(ServerboundPacket::Unknown, ServerboundPacket::Java),
            ClientPlatform::Bedrock(_) => {
                generated_packets::deserialize_bedrock_serverbound_packet(
                    self.packet_id,
                    &self.payload,
                )
                .map_or(ServerboundPacket::Unknown, ServerboundPacket::Bedrock)
            }
            ClientPlatform::SimulatedPlayer(_) => ServerboundPacket::Unknown,
        };

        Self::Wit {
            player: player_res,
            packet,
            packet_id: self.packet_id,
            raw_payload: self.payload.to_vec(),
            cancelled: self.cancelled,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        data.cleanup_event(state);
        self.packet_id = data.packet_id;
        self.payload = data.raw_payload.into();
        self.cancelled = data.cancelled;
    }

    fn from_wasm_event(_data: Self::Wit, _state: &mut PluginHostState) -> Self {
        panic!("Modifying packets from WASM is not yet supported in this simple implementation.");
    }
}

impl ToFromWasmEvent for PacketSentEvent {
    type Wit = PacketSentEventData;

    fn to_wasm_event(&self, state: &mut PluginHostState) -> Self::Wit {
        let player_res = state
            .add(self.player.clone())
            .expect("failed to add player resource");

        let packet = match self.player.client.as_ref() {
            ClientPlatform::Java(_) => {
                generated_packets::clientbound_java_any_to_wit(self.packet.as_ref())
                    .map_or(ClientboundPacket::Unknown, ClientboundPacket::Java)
            }
            ClientPlatform::Bedrock(_) => {
                generated_packets::clientbound_bedrock_any_to_wit(self.packet.as_ref())
                    .map_or(ClientboundPacket::Unknown, ClientboundPacket::Bedrock)
            }
            ClientPlatform::SimulatedPlayer(_) => ClientboundPacket::Unknown,
        };

        Self::Wit {
            player: player_res,
            packet,
            packet_id: self.packet_id,
            raw_payload: self.payload.iter().copied().collect(),
            extra_packets: self
                .extra_packets
                .iter()
                .map(|(id, payload)| RawPacket {
                    packet_id: *id,
                    payload: payload.to_vec(),
                })
                .collect(),
            cancelled: self.cancelled,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        data.cleanup_event(state);
        self.packet_id = data.packet_id;
        self.payload = data.raw_payload.into();
        self.extra_packets = data
            .extra_packets
            .into_iter()
            .map(|p| (p.packet_id, p.payload.into()))
            .collect();
        self.cancelled = data.cancelled;
    }

    fn from_wasm_event(_data: Self::Wit, _state: &mut PluginHostState) -> Self {
        panic!("Modifying packets from WASM is not yet supported.");
    }
}

const fn to_wasm_java_connection_state(state: ProtoConnectionState) -> JavaConnectionState {
    match state {
        ProtoConnectionState::HandShake => JavaConnectionState::Handshake,
        ProtoConnectionState::Status => JavaConnectionState::Status,
        ProtoConnectionState::Login | ProtoConnectionState::Transfer => JavaConnectionState::Login,
        ProtoConnectionState::Config => JavaConnectionState::Config,
        ProtoConnectionState::Play => JavaConnectionState::Play,
    }
}

impl ToFromWasmEvent for JavaConnectionPacketReceivedEvent {
    type Wit = JavaConnectionPacketReceivedEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            connection_id: self.connection_id,
            version: crate::player::to_wasm_java_version(self.version),
            state: to_wasm_java_connection_state(self.state),
            packet_id: self.packet_id,
            raw_payload: self.payload.to_vec(),
            cancelled: self.cancelled,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        data.cleanup_event(state);

        self.packet_id = data.packet_id;
        self.payload = data.raw_payload.into();
        self.cancelled = data.cancelled;
    }

    fn from_wasm_event(_data: Self::Wit, _state: &mut PluginHostState) -> Self {
        panic!("Modifying packets from WASM is not yet supported.");
    }
}

impl ToFromWasmEvent for JavaConnectionPacketSentEvent {
    type Wit = JavaConnectionPacketSentEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            connection_id: self.connection_id,
            version: crate::player::to_wasm_java_version(self.version),
            state: to_wasm_java_connection_state(self.state),
            packet_id: self.packet_id,
            raw_payload: self.payload.to_vec(),
            extra_packets: self
                .extra_packets
                .iter()
                .map(|(id, payload)| RawPacket {
                    packet_id: *id,
                    payload: payload.to_vec(),
                })
                .collect(),
            cancelled: self.cancelled,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        data.cleanup_event(state);

        self.packet_id = data.packet_id;
        self.payload = data.raw_payload.into();
        self.extra_packets = data
            .extra_packets
            .into_iter()
            .map(|p| (p.packet_id, p.payload.into()))
            .collect();
        self.cancelled = data.cancelled;
    }

    fn from_wasm_event(_data: Self::Wit, _state: &mut PluginHostState) -> Self {
        panic!("Modifying packets from WASM is not yet supported in this simple implementation.");
    }
}

impl ToFromWasmEvent for BedrockConnectionPacketReceivedEvent {
    type Wit = BedrockConnectionPacketReceivedEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            connection_id: self.connection_id,
            protocol_version: self.protocol_version,
            version: crate::player::to_wasm_bedrock_version(self.version),
            packet_id: self.packet_id,
            raw_payload: self.payload.to_vec(),
            cancelled: self.cancelled,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        data.cleanup_event(state);

        self.packet_id = data.packet_id;
        self.payload = data.raw_payload.into();
        self.cancelled = data.cancelled;
    }

    fn from_wasm_event(_data: Self::Wit, _state: &mut PluginHostState) -> Self {
        panic!("Modifying packets from WASM is not yet supported in this simple implementation.");
    }
}

impl ToFromWasmEvent for BedrockConnectionPacketSentEvent {
    type Wit = BedrockConnectionPacketSentEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            connection_id: self.connection_id,
            protocol_version: self.protocol_version,
            version: crate::player::to_wasm_bedrock_version(self.version),
            packet_id: self.packet_id,
            raw_payload: self.payload.to_vec(),
            extra_packets: self
                .extra_packets
                .iter()
                .map(|(id, payload)| RawPacket {
                    packet_id: *id,
                    payload: payload.to_vec(),
                })
                .collect(),
            cancelled: self.cancelled,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        data.cleanup_event(state);

        self.packet_id = data.packet_id;
        self.payload = data.raw_payload.into();
        self.extra_packets = data
            .extra_packets
            .into_iter()
            .map(|p| (p.packet_id, p.payload.into()))
            .collect();
        self.cancelled = data.cancelled;
    }

    fn from_wasm_event(_data: Self::Wit, _state: &mut PluginHostState) -> Self {
        panic!("Modifying packets from WASM is not yet supported in this simple implementation.");
    }
}

impl ToFromWasmEvent for ServerCommandEvent {
    type Wit = ServerCommandEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            command: self.command.clone(),
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            command: data.command,
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for ServerBroadcastEvent {
    type Wit = ServerBroadcastEventData;

    fn to_wasm_event(&self, state: &mut PluginHostState) -> Self::Wit {
        let message = state
            .add(self.message.clone())
            .expect("failed to add text-component resource");
        let sender = state
            .add(self.sender.clone())
            .expect("failed to add text-component resource");

        Self::Wit {
            message,
            sender,
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, state: &mut PluginHostState) -> Self {
        Self {
            message: consume_text_component(state, &data.message),
            sender: consume_text_component(state, &data.sender),
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for ServerListPingEvent {
    type Wit = ServerListPingEventData;

    fn to_wasm_event(&self, state: &mut PluginHostState) -> Self::Wit {
        let motd = state
            .add(self.motd.clone())
            .expect("failed to add text-component resource");

        Self::Wit {
            hostname: self.hostname().to_string(),
            address: ServerListPingAddress {
                host: self.address().host().to_string(),
                port: self.address().port(),
            },
            motd,
            max_players: self.max_players,
            num_players: self.num_players,
            favicon: self.favicon.clone(),
        }
    }

    fn from_wasm_event(data: Self::Wit, state: &mut PluginHostState) -> Self {
        Self {
            hostname: data.hostname,
            address:
                pumpkin_core::plugin::api::events::server::list_ping::ServerListPingAddress::new(
                    data.address.host,
                    data.address.port,
                ),
            motd: consume_text_component(state, &data.motd),
            max_players: data.max_players,
            num_players: data.num_players,
            favicon: data.favicon,
        }
    }

    fn apply_wasm_event(&mut self, data: Self::Wit, state: &mut PluginHostState) {
        let returned = Self::from_wasm_event(data, state);
        self.motd = returned.motd;
        self.max_players = returned.max_players;
        self.num_players = returned.num_players;
        self.favicon = returned.favicon;
    }
}

impl ToFromWasmEvent for ServerLoadEvent {
    type Wit = ServerLoadEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            load_type: match self.load_type {
                LoadType::Startup => ServerLoadType::Startup,
                LoadType::Reload => ServerLoadType::Reload,
            },
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            load_type: match data.load_type {
                ServerLoadType::Startup => LoadType::Startup,
                ServerLoadType::Reload => LoadType::Reload,
            },
        }
    }
}

impl ToFromWasmEvent for ServerTickEndEvent {
    type Wit = ServerTickEndEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            tick: self.tick,
            duration_nanos: self.duration_nanos,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            tick: data.tick,
            duration_nanos: data.duration_nanos,
        }
    }
}

impl ToFromWasmEvent for TabCompleteEvent {
    type Wit = TabCompleteEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            buffer: self.buffer.clone(),
            completions: self.completions.clone(),
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            buffer: data.buffer,
            completions: data.completions,
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for PluginEnableEvent {
    type Wit = PluginEnableEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            plugin_name: self.plugin_name.clone(),
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            plugin_name: data.plugin_name,
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for PluginDisableEvent {
    type Wit = PluginDisableEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            plugin_name: self.plugin_name.clone(),
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            plugin_name: data.plugin_name,
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for ServiceRegisterEvent {
    type Wit = ServiceRegisterEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            service_name: self.service_name.clone(),
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            service_name: data.service_name,
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for ServiceUnregisterEvent {
    type Wit = ServiceUnregisterEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            service_name: self.service_name.clone(),
            cancelled: self.cancelled,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            service_name: data.service_name,
            cancelled: data.cancelled,
        }
    }
}

impl ToFromWasmEvent for ServerTickStartEvent {
    type Wit = ServerTickStartEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit { tick: self.tick }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self { tick: data.tick }
    }
}

impl ToFromWasmEvent for MapInitializeEvent {
    type Wit = MapInitializeEventData;

    fn to_wasm_event(&self, _state: &mut PluginHostState) -> Self::Wit {
        Self::Wit {
            map_id: self.map_id,
        }
    }

    fn from_wasm_event(data: Self::Wit, _state: &mut PluginHostState) -> Self {
        Self {
            map_id: data.map_id,
        }
    }
}
