import com.mojang.brigadier.CommandDispatcher;
import com.mojang.brigadier.arguments.ArgumentType;
import com.mojang.brigadier.builder.ArgumentBuilder;
import com.mojang.brigadier.builder.LiteralArgumentBuilder;
import com.mojang.brigadier.builder.RequiredArgumentBuilder;
import it.unimi.dsi.fastutil.ints.Int2ObjectOpenHashMap;
import java.lang.reflect.*;
import java.net.InetSocketAddress;
import java.nio.file.*;
import java.time.Instant;
import java.util.*;
import java.util.concurrent.*;
import java.util.function.BooleanSupplier;
import java.util.function.Consumer;
import java.util.function.Predicate;
import net.minecraft.SharedConstants;
import net.minecraft.client.multiplayer.*;
import net.minecraft.commands.CommandBuildContext;
import net.minecraft.core.*;
import net.minecraft.core.component.DataComponents;
import net.minecraft.core.registries.*;
import net.minecraft.nbt.*;
import net.minecraft.network.*;
import net.minecraft.network.chat.*;
import net.minecraft.network.protocol.*;
import net.minecraft.network.protocol.common.*;
import net.minecraft.network.protocol.common.custom.BrandPayload;
import net.minecraft.network.protocol.configuration.*;
import net.minecraft.network.protocol.game.*;
import net.minecraft.network.protocol.login.*;
import net.minecraft.network.protocol.ping.*;
import net.minecraft.network.protocol.status.*;
import net.minecraft.network.syncher.*;
import net.minecraft.resources.Identifier;
import net.minecraft.server.Bootstrap;
import net.minecraft.server.level.*;
import net.minecraft.server.network.EventLoopGroupHolder;
import net.minecraft.util.*;
import net.minecraft.world.InteractionHand;
import net.minecraft.world.effect.*;
import net.minecraft.world.entity.*;
import net.minecraft.world.entity.ai.attributes.AttributeModifier;
import net.minecraft.world.entity.player.*;
import net.minecraft.world.flag.FeatureFlags;
import net.minecraft.world.inventory.*;
import net.minecraft.world.item.*;
import net.minecraft.world.item.alchemy.*;
import net.minecraft.world.item.enchantment.Enchantments;
import net.minecraft.world.level.*;
import net.minecraft.world.level.block.*;
import net.minecraft.world.level.block.entity.*;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.chunk.*;
import net.minecraft.world.level.chunk.storage.*;
import net.minecraft.world.level.storage.TagValueInput;
import net.minecraft.world.phys.*;

/**
 * Prueft einen laufenden Server mit den Protokollklassen einer lokal installierten Spielversion.
 *
 * Aufrufe: play HOST PORT WELTORDNER | life HOST PORT | duel HOST PORT | magic HOST PORT | tour HOST PORT CHUNKS | crypto HOST PORT
 *
 * Eigener Quelltext. Er benutzt die Klassen der Installation nur zur Laufzeit und enthaelt nichts daraus.
 */
public final class ClientCheck {
    static final List<String> PROBLEMS = Collections.synchronizedList(new ArrayList<>());
    static int checks;
    /** Das Spiel leitet System.out in sein eigenes Protokoll um, deshalb ein direkter Ausgang. */
    static final java.io.PrintStream OUT = new java.io.PrintStream(new java.io.FileOutputStream(java.io.FileDescriptor.out), true, java.nio.charset.StandardCharsets.UTF_8);

    static void check(boolean ok, String what) {
        checks++;
        OUT.println((ok ? "  ok      " : "  FEHLER  ") + what);
        if (!ok) PROBLEMS.add(what);
    }

    static void problem(String what) {
        OUT.println("  PROBLEM " + what);
        PROBLEMS.add(what);
    }

    /** Erwartete Metadaten je Entitaetsart: Index auf Serialisierer. */
    static Map<Integer, EntityDataSerializer<?>> layout(Class<?> type) throws Exception {
        var out = new HashMap<Integer, EntityDataSerializer<?>>();
        for (Class<?> c = type; c != null; c = c.getSuperclass()) {
            for (Field f : c.getDeclaredFields()) {
                if (f.getType() != EntityDataAccessor.class || !Modifier.isStatic(f.getModifiers())) continue;
                f.setAccessible(true);
                var accessor = (EntityDataAccessor<?>) f.get(null);
                out.put(accessor.id(), accessor.serializer());
            }
        }
        return out;
    }

    /** Ein Client ohne Darstellung. */
    static final class Client implements InvocationHandler {
        final String name;
        final int view;
        /** Nur fuer die Serverliste: nimmt Antworten entgegen, statt sie auszuwerten. */
        Consumer<Packet<?>> sink;
        Connection connection;
        final RegistryDataCollector collector = new RegistryDataCollector();
        final KnownPacksManager packs = new KnownPacksManager();
        volatile RegistryAccess.Frozen registries;
        PalettedContainerFactory containers;
        volatile boolean playing;
        volatile String closed;
        final Map<Long, LevelChunkSection[]> chunks = new ConcurrentHashMap<>();
        final Map<String, Integer> seen = new ConcurrentSkipListMap<>();
        final List<Packet<?>> log = Collections.synchronizedList(new ArrayList<>());
        final Map<Integer, ClientboundAddEntityPacket> entities = new ConcurrentHashMap<>();
        final ItemStack[] inventory = new ItemStack[46];
        volatile List<ItemStack> window = List.of();
        volatile int windowId, state, entityId, sequence, acked;
        volatile MenuType<?> menu;
        volatile ItemStack cursor = ItemStack.EMPTY;
        volatile Vec3 pos;
        volatile float yaw, pitch, health = -1;
        volatile GameType mode;
        volatile boolean silent;
        volatile String serverHash;
        volatile com.mojang.authlib.GameProfile profile;
        volatile CommandDispatcher<Object> commands;
        Map<Integer, EntityDataSerializer<?>> playerLayout;
        long bytesInChunks;
        int ticks;

        Client(String name, int view) {
            this.name = name;
            this.view = view;
            Arrays.fill(inventory, ItemStack.EMPTY);
        }

        @SuppressWarnings("unchecked")
        <T> T listener(Class<T> type) {
            return (T) Proxy.newProxyInstance(type.getClassLoader(), new Class<?>[] {type}, this);
        }

        void connect(String host, int port) throws Exception {
            playerLayout = layout(net.minecraft.world.entity.player.Player.class);
            connection = Connection.connectToServer(new InetSocketAddress(host, port), EventLoopGroupHolder.remote(false), null);
            connection.initiateServerboundPlayConnection(host, port, listener(ClientLoginPacketListener.class));
            connection.send(new ServerboundHelloPacket(name, UUID.nameUUIDFromBytes(("OfflinePlayer:" + name).getBytes())));
        }

        void send(Packet<?> packet) {
            connection.send(packet);
        }

        @Override
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            switch (method.getName()) {
                case "flow": return PacketFlow.CLIENTBOUND;
                case "isAcceptingMessages": return connection.isConnected();
                case "toString": return "Pruefer " + name;
                case "hashCode": return System.identityHashCode(this);
                case "equals": return proxy == args[0];
                case "onDisconnect":
                    closed = ((DisconnectionDetails) args[0]).reason().getString();
                    return null;
                case "createDisconnectionInfo":
                    problem(name + ": Verbindung bricht ab: " + trace((Throwable) args[1]));
                    break;
                case "onPacketError":
                    problem(name + ": " + args[0].getClass().getSimpleName() + ": " + trace((Throwable) args[1]));
                    return null;
                default:
            }
            if (method.getReturnType() == void.class && args != null && args.length == 1 && args[0] instanceof Packet<?> packet) {
                seen.merge(packet.getClass().getSimpleName(), 1, Integer::sum);
                if (!(packet instanceof ClientboundLevelChunkWithLightPacket)) log.add(packet);
                try {
                    on(packet);
                } catch (Throwable e) {
                    problem(name + ": Auswertung von " + packet.getClass().getSimpleName() + ": " + trace(e));
                }
                return null;
            }
            return method.isDefault() ? InvocationHandler.invokeDefault(proxy, method, args) : null;
        }

        static String trace(Throwable e) {
            var out = new StringBuilder();
            for (Throwable t = e; t != null; t = t.getCause()) {
                out.append(t).append(" @ ");
                var stack = t.getStackTrace();
                for (int i = 0; i < Math.min(3, stack.length); i++) out.append(stack[i]).append(" < ");
            }
            return out.toString();
        }

        void on(Packet<?> packet) throws Exception {
            if (sink != null) {
                sink.accept(packet);
                return;
            }
            switch (packet) {
                // ---- Anmeldung
                case ClientboundHelloPacket p -> {
                    var key = Crypt.generateSecretKey();
                    var publicKey = p.getPublicKey();
                    serverHash = new java.math.BigInteger(Crypt.digestData(p.getServerId(), publicKey, key)).toString(16);
                    var decrypt = Crypt.getCipher(2, key);
                    var encrypt = Crypt.getCipher(1, key);
                    OUT.println("  Schluessel: " + ((java.security.interfaces.RSAKey) publicKey).getModulus().bitLength() + " Bit, Anmeldung verlangt: " + p.shouldAuthenticate());
                    connection.send(new ServerboundKeyPacket(key, publicKey, p.getChallenge()),
                        io.netty.channel.ChannelFutureListener.CLOSE_ON_FAILURE);
                    connection.setEncryptionKey(decrypt, encrypt);
                }
                case ClientboundLoginCompressionPacket p -> connection.setupCompression(p.getCompressionThreshold(), false);
                case ClientboundLoginDisconnectPacket p -> closed = p.reason().getString();
                case ClientboundLoginFinishedPacket p -> {
                    profile = p.gameProfile();
                    connection.setupInboundProtocol(ConfigurationProtocols.CLIENTBOUND, listener(ClientConfigurationPacketListener.class));
                    connection.send(ServerboundLoginAcknowledgedPacket.INSTANCE);
                    connection.setupOutboundProtocol(ConfigurationProtocols.SERVERBOUND);
                    connection.send(new ServerboundCustomPayloadPacket(new BrandPayload("vanilla")));
                    connection.send(new ServerboundClientInformationPacket(new ClientInformation("de_de", view,
                        ChatVisiblity.FULL, true, 127, HumanoidArm.RIGHT, false, true, ParticleStatus.ALL)));
                }
                // ---- Konfiguration
                case ClientboundRegistryDataPacket p -> collector.appendContents(p.registry(), p.entries());
                case ClientboundUpdateTagsPacket p -> collector.appendTags(p.tags());
                case ClientboundSelectKnownPacks p -> {
                    var chosen = packs.trySelectingPacks(p.knownPacks());
                    if (chosen.isEmpty()) problem("Das Grunddatenpaket wird nicht erkannt: " + p.knownPacks());
                    connection.send(new ServerboundSelectKnownPacks(chosen));
                }
                case ClientboundFinishConfigurationPacket p -> {
                    try (var resources = packs.createResourceManager()) {
                        registries = collector.collectGameRegistries(resources, ClientRegistryLayer.createRegistryAccess().compositeAccess(), false);
                    }
                    containers = PalettedContainerFactory.create(registries);
                    var decorator = RegistryFriendlyByteBuf.decorator(registries);
                    connection.setupInboundProtocol(GameProtocols.CLIENTBOUND_TEMPLATE.bind(decorator), listener(ClientGamePacketListener.class));
                    connection.send(ServerboundFinishConfigurationPacket.INSTANCE);
                    connection.setupOutboundProtocol(GameProtocols.SERVERBOUND_TEMPLATE.bind(decorator, new GameProtocols.Context() {
                        public boolean hasInfiniteMaterials() { return true; }
                        public boolean canUseCommandBlocks() { return false; }
                    }));
                }
                // ---- Spiel
                case ClientboundLoginPacket p -> {
                    entityId = p.playerId();
                    mode = p.commonPlayerSpawnInfo().gameType();
                    playing = true;
                }
                case ClientboundRespawnPacket p -> mode = p.commonPlayerSpawnInfo().gameType();
                case ClientboundPlayerPositionPacket p -> {
                    pos = p.change().position();
                    yaw = p.change().yRot();
                    pitch = p.change().xRot();
                    send(new ServerboundAcceptTeleportationPacket(p.id(), pos.x, pos.y, pos.z, yaw, pitch));
                }
                case ClientboundKeepAlivePacket p -> send(new ServerboundKeepAlivePacket(p.getId()));
                case ClientboundPingPacket p -> send(new ServerboundPongPacket(p.getId()));
                case ClientboundChunkBatchFinishedPacket p -> send(new ServerboundChunkBatchReceivedPacket(30f));
                case ClientboundLevelChunkWithLightPacket p -> chunk(p);
                case ClientboundForgetLevelChunkPacket p -> chunks.remove(ChunkPos.pack(p.pos().x(), p.pos().z()));
                case ClientboundBlockUpdatePacket p -> set(p.getPos(), p.getBlockState());
                case ClientboundSectionBlocksUpdatePacket p -> p.runUpdates(this::set);
                case ClientboundBlockChangedAckPacket p -> acked = p.sequence();
                case ClientboundContainerSetContentPacket p -> {
                    state = p.stateId();
                    cursor = p.carriedItem();
                    if (p.containerId() == 0) {
                        if (p.items().size() != 46) problem("Eigenes Inventar mit " + p.items().size() + " Plaetzen");
                        for (int i = 0; i < 46; i++) inventory[i] = p.items().get(i);
                    } else {
                        window = new ArrayList<>(p.items());
                    }
                }
                case ClientboundContainerSetSlotPacket p -> {
                    state = p.getStateId();
                    if (p.getContainerId() == 0) inventory[p.getSlot()] = p.getItem();
                    else window.set(p.getSlot(), p.getItem());
                }
                case ClientboundSetCursorItemPacket p -> cursor = p.contents();
                case ClientboundOpenScreenPacket p -> { windowId = p.getContainerId(); menu = p.getType(); window = List.of(); }
                case ClientboundContainerClosePacket p -> { windowId = 0; menu = null; }
                case ClientboundSetHealthPacket p -> health = p.getHealth();
                case ClientboundGameEventPacket p -> {
                    if (p.getEvent() == ClientboundGameEventPacket.CHANGE_GAME_MODE) mode = GameType.byId((int) p.getParam());
                }
                case ClientboundAddEntityPacket p -> entities.put(p.getId(), p);
                case ClientboundRemoveEntitiesPacket p -> p.entityIds().forEach((int id) -> entities.remove(id));
                case ClientboundSetEntityDataPacket p -> metadata(p);
                case ClientboundUpdateAttributesPacket p -> {
                    for (var a : p.getValues()) {
                        if (!a.attribute().value().isClientSyncable()) problem("Attribut nicht fuer Clients: " + a.attribute());
                    }
                }
                case ClientboundCommandsPacket p -> commands = new CommandDispatcher<>(p.getRoot(
                    CommandBuildContext.simple(registries, FeatureFlags.DEFAULT_FLAGS), new ClientboundCommandsPacket.NodeBuilder<Object>() {
                        public ArgumentBuilder<Object, ?> createLiteral(String text) { return LiteralArgumentBuilder.literal(text); }
                        public ArgumentBuilder<Object, ?> createArgument(String text, ArgumentType<?> type, Identifier suggestions) {
                            if (suggestions == null || !suggestions.toString().equals("minecraft:ask_server")) problem("Vorschlaege: " + suggestions);
                            return RequiredArgumentBuilder.argument(text, type);
                        }
                        public ArgumentBuilder<Object, ?> configure(ArgumentBuilder<Object, ?> node, boolean executable, boolean restricted) {
                            return executable ? node.executes(c -> 1) : node;
                        }
                    }));
                case ClientboundDisconnectPacket p -> closed = p.reason().getString();
                default -> { }
            }
        }

        void metadata(ClientboundSetEntityDataPacket packet) throws Exception {
            Map<Integer, EntityDataSerializer<?>> layout = playerLayout;
            var entity = entities.get(packet.id());
            if (entity != null && entity.getType() != EntityTypes.PLAYER) {
                String type = BuiltInRegistries.ENTITY_TYPE.getKey(entity.getType()).getPath();
                layout = layout(switch (type) {
                    case "item" -> net.minecraft.world.entity.item.ItemEntity.class;
                    case "falling_block" -> net.minecraft.world.entity.item.FallingBlockEntity.class;
                    case "tnt" -> net.minecraft.world.entity.item.PrimedTnt.class;
                    case "arrow" -> net.minecraft.world.entity.projectile.arrow.Arrow.class;
                    case "spectral_arrow" -> net.minecraft.world.entity.projectile.arrow.SpectralArrow.class;
                    case "snowball", "egg", "ender_pearl", "splash_potion", "experience_bottle" ->
                        net.minecraft.world.entity.projectile.throwableitemprojectile.ThrowableItemProjectile.class;
                    default -> throw new IllegalStateException("unerwartete Entitaet " + type);
                });
            }
            for (var value : packet.packedItems()) {
                if (layout.get(value.id()) != value.serializer()) problem("Metadatum " + value.id() + " hat den falschen Typ");
            }
        }

        void chunk(ClientboundLevelChunkWithLightPacket packet) {
            var buffer = packet.chunkData().getReadBuffer();
            bytesInChunks += buffer.readableBytes();
            var sections = new LevelChunkSection[24];
            for (int i = 0; i < 24; i++) {
                sections[i] = new LevelChunkSection(containers);
                int announced = buffer.getShort(buffer.readerIndex());
                sections[i].read(buffer);
                sections[i].recalcBlockCounts();
                int real = 0;
                if (!sections[i].hasOnlyAir()) {
                    for (int j = 0; j < 4096; j++) real += sections[i].getBlockState(j & 15, j >> 8, j >> 4 & 15).isAir() ? 0 : 1;
                }
                if (announced != real) problem("Abschnitt " + i + ": " + announced + " Bloecke gemeldet, " + real + " vorhanden");
            }
            if (buffer.isReadable()) problem("Chunk hat " + buffer.readableBytes() + " ueberzaehlige Bytes");
            packet.chunkData().getHeightmaps().forEach((type, data) -> {
                if (!type.sendToClient() || data.length != 37) problem("Hoehenkarte " + type + " mit " + data.length + " Werten");
            });
            packet.chunkData().forEachBlockEntityTag(packet.x(), packet.z(), (at, type, tag) -> {
                var local = sections[(at.getY() + 64) >> 4].getBlockState(at.getX() & 15, at.getY() & 15, at.getZ() & 15);
                if (!type.isValid(local)) problem("Zusatzdaten " + BuiltInRegistries.BLOCK_ENTITY_TYPE.getKey(type) + " passen nicht zu " + local);
            });
            var light = packet.lightData();
            if (light.skyYMask().cardinality() != light.skyUpdates().size() || light.blockYMask().cardinality() != light.blockUpdates().size()
                || light.skyYMask().intersects(light.emptySkyYMask()) || light.blockYMask().intersects(light.emptyBlockYMask())
                || light.skyYMask().length() > 26 || light.emptyBlockYMask().length() > 26) problem("Lichtmasken passen nicht zu den Daten");
            chunks.put(ChunkPos.pack(packet.x(), packet.z()), sections);
        }

        void set(BlockPos at, BlockState state) {
            var sections = chunks.get(ChunkPos.pack(at.getX() >> 4, at.getZ() >> 4));
            if (sections == null) problem("Blockaenderung in unbekanntem Chunk bei " + at);
            else sections[(at.getY() + 64) >> 4].setBlockState(at.getX() & 15, at.getY() & 15, at.getZ() & 15, state);
        }

        BlockState block(BlockPos at) {
            var sections = chunks.get(ChunkPos.pack(at.getX() >> 4, at.getZ() >> 4));
            return sections == null ? null : sections[(at.getY() + 64) >> 4].getBlockState(at.getX() & 15, at.getY() & 15, at.getZ() & 15);
        }

        boolean is(BlockPos at, Block block) {
            var state = block(at);
            return state != null && state.is(block);
        }

        /** Wie der echte Client: jeden Tick ein Abschluss, jede Sekunde der Ort. */
        void tick() {
            if (connection == null) return;
            connection.tick();
            if (!playing || closed != null || pos == null || !connection.isConnected()) return;
            if (++ticks % 20 == 0 && !silent) send(new ServerboundMovePlayerPacket.PosRot(pos, yaw, pitch, true, false));
            send(ServerboundClientTickEndPacket.INSTANCE);
        }

        // ---- Handlungen
        void look(float yaw, float pitch) {
            this.yaw = yaw;
            this.pitch = pitch;
            send(new ServerboundMovePlayerPacket.PosRot(pos, yaw, pitch, true, false));
        }

        void walk(double dx, double dz, int steps) throws Exception {
            for (int i = 0; i < steps; i++) {
                pos = pos.add(dx, 0, dz);
                send(new ServerboundMovePlayerPacket.PosRot(pos, yaw, pitch, true, false));
                Thread.sleep(50);
            }
        }

        /** Faellt wie der echte Client, ein Ort je Tick. */
        void fall(double floor) throws Exception {
            double speed = 0;
            while (pos.y > floor) {
                speed = (speed - 0.08) * 0.98;
                pos = new Vec3(pos.x, Math.max(floor, pos.y + speed), pos.z);
                send(new ServerboundMovePlayerPacket.Pos(pos, pos.y == floor, false));
                Thread.sleep(50);
            }
        }

        /** Blickt auf einen Block und benutzt den Gegenstand in der Hand. */
        void useAt(BlockPos at) {
            var to = Vec3.atCenterOf(at).subtract(pos.add(0, 1.62, 0));
            look((float) Math.toDegrees(Math.atan2(-to.x, to.z)), (float) Math.toDegrees(-Math.atan2(to.y, Math.hypot(to.x, to.z))));
            use(at, Direction.UP);
            send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++sequence, yaw, pitch));
        }

        void command(String text) { send(new ServerboundChatCommandPacket(text)); }

        void give(int slot, ItemStack stack) {
            send(new ServerboundSetCreativeModeSlotPacket(slot, stack));
            inventory[slot] = stack;
        }

        void hold(int slot) { send(new ServerboundSetCarriedItemPacket(slot)); }

        /** Benutzt den Gegenstand in der Hand in Blickrichtung. */
        void useItem() { send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++sequence, yaw, pitch)); }

        /** Leert die Taschen und legt etwas in die Hand. */
        void take(String item, Item expected) throws Exception {
            command("clear");
            await(() -> inventory[36].isEmpty(), 2000);
            command("give @s " + item);
            if (!await(() -> inventory[36].is(expected), 3000)) problem("Nicht erhalten: " + item);
            hold(0);
        }

        /** Letzter gemeldeter Wert eines Metadatums. */
        Object shown(int entity, int index) {
            var packet = last(ClientboundSetEntityDataPacket.class, p -> p.id() == entity && p.packedItems().stream().anyMatch(v -> v.id() == index));
            return packet == null ? null : packet.packedItems().stream().filter(v -> v.id() == index).findFirst().get().value();
        }

        ClientboundUpdateMobEffectPacket effect(Holder<MobEffect> effect) {
            return last(ClientboundUpdateMobEffectPacket.class, p -> p.getEntityId() == entityId && p.getEffect().equals(effect));
        }

        int use(BlockPos at, Direction face) {
            var hit = Vec3.atCenterOf(at).add(face.getStepX() * 0.5, face.getStepY() * 0.5, face.getStepZ() * 0.5);
            send(new ServerboundUseItemOnPacket(InteractionHand.MAIN_HAND, new BlockHitResult(hit, face, at, false), ++sequence));
            return sequence;
        }

        int action(ServerboundPlayerActionPacket.Action action, BlockPos at) {
            send(new ServerboundPlayerActionPacket(action, at, Direction.UP, ++sequence));
            return sequence;
        }

        void click(int slot, int button, ContainerInput mode, Map<Integer, ItemStack> guess) {
            var changed = new Int2ObjectOpenHashMap<HashedStack>();
            guess.forEach((i, s) -> changed.put((int) i, HashedStack.create(s, c -> 0)));
            send(new ServerboundContainerClickPacket(windowId, state, (short) slot, (byte) button, mode, changed, HashedStack.create(cursor, c -> 0)));
        }

        boolean await(BooleanSupplier condition, int millis) throws Exception {
            long end = System.nanoTime() + millis * 1_000_000L;
            while (System.nanoTime() < end) {
                if (condition.getAsBoolean()) return true;
                if (closed != null) break;
                Thread.sleep(10);
            }
            return condition.getAsBoolean();
        }

        void expect(String what, BooleanSupplier condition) throws Exception {
            boolean ok = await(condition, 4000);
            check(ok, what);
        }

        <T extends Packet<?>> T last(Class<T> type, Predicate<T> filter) {
            synchronized (log) {
                for (int i = log.size() - 1; i >= 0; i--) {
                    if (type.isInstance(log.get(i)) && filter.test(type.cast(log.get(i)))) return type.cast(log.get(i));
                }
            }
            return null;
        }

        boolean got(Class<? extends Packet<?>> type) { return last(type, p -> true) != null; }

        boolean told(String part) {
            return last(ClientboundSystemChatPacket.class, p -> p.content().getString().contains(part)) != null;
        }

        /** Unabhaengig davon, zu welcher Anmeldung die Registry-Eintraege gehoeren. */
        Tag encode(ItemStack stack) {
            return ItemStack.CODEC.encodeStart(registries.createSerializationContext(NbtOps.INSTANCE), stack).getOrThrow();
        }

        int count(Item item) {
            int n = 0;
            for (var s : inventory) if (s.is(item)) n += s.getCount();
            return n;
        }
    }

    static final List<Client> CLIENTS = new CopyOnWriteArrayList<>();

    static Client join(String host, int port, String name, int view) throws Exception {
        var client = new Client(name, view);
        client.connect(host, port);
        CLIENTS.add(client);
        return client;
    }

    static ItemStack stack(Item item, int count) { return new ItemStack(item, count); }

    public static void main(String[] args) throws Exception {
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();
        var ticker = new Thread(() -> {
            while (true) {
                try {
                    Thread.sleep(50);
                    CLIENTS.forEach(Client::tick);
                } catch (InterruptedException e) {
                    return;
                } catch (Throwable e) {
                    problem("Takt: " + Client.trace(e));
                }
            }
        });
        ticker.setDaemon(true);
        ticker.start();
        try {
            switch (args[0]) {
            case "play" -> { status(args[1], Integer.parseInt(args[2])); play(args[1], Integer.parseInt(args[2]), args[3]); }
            case "life" -> life(args[1], Integer.parseInt(args[2]));
            case "duel" -> duel(args[1], Integer.parseInt(args[2]));
            case "magic" -> magic(args[1], Integer.parseInt(args[2]));
            case "tour" -> tour(args[1], Integer.parseInt(args[2]), Integer.parseInt(args[3]));
            case "crypto" -> crypto(args[1], Integer.parseInt(args[2]));
            default -> throw new IllegalArgumentException(args[0]);
            }
        } catch (Throwable e) {
            problem("Abbruch: " + Client.trace(e));
        }
        OUT.println(checks + " Pruefungen, " + PROBLEMS.size() + " Probleme");
        PROBLEMS.stream().distinct().limit(30).forEach(p -> OUT.println("  - " + p));
        OUT.flush();
        Runtime.getRuntime().halt(PROBLEMS.isEmpty() ? 0 : 1);
    }

    static void status(String host, int port) throws Exception {
        OUT.println("Serverliste");
        var answers = new ConcurrentLinkedQueue<Packet<?>>();
        var connection = Connection.connectToServer(new InetSocketAddress(host, port), EventLoopGroupHolder.remote(false), null);
        var client = new Client("Status", 2);
        client.sink = answers::add;
        client.connection = connection;
        connection.initiateServerboundStatusConnection(host, port, client.listener(ClientStatusPacketListener.class));
        connection.send(ServerboundStatusRequestPacket.INSTANCE);
        connection.send(new ServerboundPingRequestPacket(4711L));
        client.await(() -> { connection.tick(); return answers.size() == 2; }, 3000);
        check(answers.size() == 2, "Status und Ping beantwortet");
        for (var answer : answers) {
            if (answer instanceof ClientboundStatusResponsePacket p) {
                var version = p.status().version().orElseThrow();
                check(version.protocol() == SharedConstants.getCurrentVersion().protocolVersion(), "Protokoll " + version.protocol() + " (" + version.name() + ")");
                p.status().favicon().ifPresent(icon -> check(icon.iconBytes().length > 60, "Symbol mit " + icon.iconBytes().length + " Bytes"));
                OUT.println("  Beschreibung: " + p.status().description().getString() + ", Spieler: " + p.status().players().map(x -> x.online() + "/" + x.max()).orElse("-"));
            }
        }
        connection.disconnect(Component.literal("fertig"));
    }

    static void enter(Client client) throws Exception {
        boolean ok = client.await(() -> client.closed != null || client.playing && client.pos != null && client.health > 0, 15000);
        check(ok && client.closed == null, client.name + " ist im Spiel" + (client.closed == null ? "" : ", getrennt: " + client.closed));
        if (client.closed != null) throw new IllegalStateException(client.closed);
        client.send(new ServerboundPlayerLoadedPacket());
        int wanted = (2 * client.view + 1) * (2 * client.view + 1);
        client.await(() -> client.chunks.size() >= wanted, 15000);
        check(client.chunks.size() >= wanted, client.chunks.size() + " Chunks erhalten, mindestens " + wanted + " erwartet");
    }

    static void play(String host, int port, String world) throws Exception {
        OUT.println("Anmeldung");
        var a = join(host, port, "Pruefer", 5);
        enter(a);
        OUT.println("  Registries: " + a.registries.listRegistryKeys().count() + ", Ort: " + a.pos + ", Modus: " + a.mode);
        var feet = BlockPos.containing(a.pos);
        check(a.block(feet).isAir() && !a.block(feet.below()).isAir(), "steht auf " + a.block(feet.below()));
        a.expect("Befehlsliste enthaelt /gamemode", () -> a.commands != null && a.commands.getRoot().getChild("gamemode") != null);
        check(!a.commands.parse("tp 1 2 3", new Object()).getReader().canRead(), "Befehle mit Angaben sind gueltig");
        check(a.got(ClientboundSetDefaultSpawnPositionPacket.class) && a.got(ClientboundSetTimePacket.class) && a.got(ClientboundPlayerInfoUpdatePacket.class), "Einstiegspunkt, Zeit und Spielerliste da");

        OUT.println("Befehle und Chat");
        a.command("gamemode creative");
        a.expect("Kreativmodus", () -> a.mode == GameType.CREATIVE && a.got(ClientboundPlayerAbilitiesPacket.class));
        a.send(new ServerboundCommandSuggestionPacket(7, "/gamemode cr"));
        a.expect("Vorschlaege", () -> {
            var s = a.last(ClientboundCommandSuggestionsPacket.class, p -> p.id() == 7);
            return s != null && s.start() == 10 && s.length() == 2 && s.suggestions().size() == 1 && s.suggestions().get(0).text().equals("creative");
        });
        a.send(new ServerboundChatPacket("Hallo Welt, äöü €", Instant.now(), 0L, Optional.empty(), new LastSeenMessages.Update(0, new BitSet(20), (byte) 0)));
        a.expect("Chat", () -> a.told("<Pruefer> Hallo Welt, äöü €"));
        a.command("title @s &aTitel | Unterzeile");
        a.expect("Titel", () -> a.got(ClientboundSetTitleTextPacket.class) && a.got(ClientboundSetSubtitleTextPacket.class) && a.got(ClientboundSetTitlesAnimationPacket.class));
        a.command("weather thunder");
        a.expect("Wetter", () -> a.last(ClientboundGameEventPacket.class, p -> p.getEvent() == ClientboundGameEventPacket.RAIN_LEVEL_CHANGE && p.getParam() > 0) != null);
        a.command("weather clear");

        OUT.println("Bauen");
        int y = feet.getY();
        var ground = new BlockPos(feet.getX() + 2, y - 1, feet.getZ() + 2);
        a.give(36, stack(Items.STONE, 64));
        a.hold(0);
        int step = a.use(ground, Direction.UP);
        a.expect("Block gesetzt und bestaetigt", () -> a.is(ground.above(), Blocks.STONE) && a.acked >= step);
        int breaking = a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());
        a.expect("Block im Kreativmodus entfernt", () -> a.block(ground.above()).isAir() && a.acked >= breaking);
        a.look(180, 20);
        a.give(37, stack(Items.OAK_STAIRS, 1));
        a.hold(1);
        a.use(ground, Direction.UP);
        a.expect("Treppe zeigt nach Norden", () -> a.is(ground.above(), Blocks.OAK_STAIRS) && a.block(ground.above()).getValue(StairBlock.FACING) == Direction.NORTH);
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());
        a.give(37, stack(Items.OAK_DOOR, 1));
        a.use(ground, Direction.UP);
        a.expect("Tuer mit zwei Haelften", () -> a.is(ground.above(), Blocks.OAK_DOOR) && a.is(ground.above(2), Blocks.OAK_DOOR));
        a.use(ground.above(), Direction.SOUTH);
        a.expect("Tuer geoeffnet", () -> a.is(ground.above(), Blocks.OAK_DOOR) && a.block(ground.above()).getValue(DoorBlock.OPEN) && a.block(ground.above(2)).getValue(DoorBlock.OPEN));
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());
        a.expect("Tuer ganz verschwunden", () -> a.block(ground.above()).isAir() && a.block(ground.above(2)).isAir());

        OUT.println("Schild");
        a.give(37, stack(Items.OAK_SIGN, 1));
        a.use(ground, Direction.UP);
        a.expect("Schild gesetzt, Eingabe geoeffnet", () -> a.is(ground.above(), Blocks.OAK_SIGN) && a.last(ClientboundOpenSignEditorPacket.class, p -> p.slot() == SignTextSlot.FRONT) != null);
        a.send(new ServerboundSignUpdatePacket(ground.above(), List.of("Zeile eins", "zwei", "", "vier"), SignTextSlot.FRONT));
        a.expect("Schildtext kommt an", () -> {
            var data = a.last(ClientboundBlockEntityDataPacket.class, p -> p.getPos().equals(ground.above()));
            if (data == null) return false;
            var sign = new SignBlockEntity(ground.above(), a.block(ground.above()));
            sign.loadWithComponents(TagValueInput.create(ProblemReporter.DISCARDING, a.registries, data.getTag()));
            var lines = sign.getText(SignTextSlot.FRONT).getMessages(false);
            return lines.get(0).getString().equals("Zeile eins") && lines.get(3).getString().equals("vier") && data.getType() == BlockEntityTypes.SIGN;
        });
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());

        OUT.println("Behaelter");
        var blade = stack(Items.DIAMOND_SWORD, 1);
        blade.enchant(a.registries.lookupOrThrow(Registries.ENCHANTMENT).getOrThrow(Enchantments.SHARPNESS), 3);
        blade.set(DataComponents.CUSTOM_NAME, Component.literal("Prüfklinge").withStyle(net.minecraft.ChatFormatting.AQUA));
        a.give(38, blade);
        a.give(37, stack(Items.CHEST, 1));
        a.use(ground, Direction.UP);
        a.expect("Truhe steht", () -> a.is(ground.above(), Blocks.CHEST));
        a.hold(5);
        a.use(ground.above(), Direction.UP);
        a.expect("Truhe offen mit 63 Plaetzen", () -> a.menu == MenuType.GENERIC_9x3 && a.window.size() == 63);
        a.expect("Deckel bewegt sich", () -> a.last(ClientboundBlockEventPacket.class, p -> p.getBlock() == Blocks.CHEST && p.getB1() == 1) != null);
        check(ItemStack.matches(a.window.get(56), blade), "Fenster zeigt das Schwert mit allen Eigenschaften");
        a.click(56, 0, ContainerInput.QUICK_MOVE, Map.of(56, ItemStack.EMPTY, 0, blade));
        a.expect("Schwert liegt in der Truhe", () -> ItemStack.matches(a.window.get(0), blade) && a.window.get(56).isEmpty());
        a.click(0, 0, ContainerInput.PICKUP, Map.of(0, ItemStack.EMPTY));
        a.expect("Schwert am Mauszeiger", () -> ItemStack.matches(a.cursor, blade) && a.window.get(0).isEmpty());
        a.click(13, 0, ContainerInput.PICKUP, Map.of());
        a.expect("Schwert abgelegt trotz falscher Vorhersage", () -> ItemStack.matches(a.window.get(13), blade) && a.cursor.isEmpty());
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.windowId = 0;
        a.expect("Deckel schliesst", () -> a.last(ClientboundBlockEventPacket.class, p -> true).getB1() == 0);
        a.expect("Schwert nicht mehr im Inventar", () -> a.inventory[38].isEmpty());

        OUT.println("Werkbank und Ofen");
        var bench = ground.east(2);
        a.give(37, stack(Items.CRAFTING_TABLE, 1));
        a.hold(1);
        a.use(bench, Direction.UP);
        a.expect("Werkbank steht", () -> a.is(bench.above(), Blocks.CRAFTING_TABLE));
        a.give(37, stack(Items.OAK_LOG, 5));
        a.hold(5);
        a.use(bench.above(), Direction.UP);
        a.expect("Werkbank offen", () -> a.menu == MenuType.CRAFTING && a.window.size() == 46);
        a.click(38, 0, ContainerInput.PICKUP, Map.of());
        a.expect("Staemme aufgenommen", () -> a.cursor.is(Items.OAK_LOG) && a.cursor.getCount() == 5);
        a.click(5, 1, ContainerInput.PICKUP, Map.of());
        a.expect("Ergebnis: 4 Bretter", () -> a.window.get(0).is(Items.OAK_PLANKS) && a.window.get(0).getCount() == 4 && a.cursor.getCount() == 4);
        a.click(0, 0, ContainerInput.QUICK_MOVE, Map.of());
        a.expect("Bretter im Inventar, Feld leer", () -> a.window.get(0).isEmpty() && a.window.get(5).isEmpty() && a.window.stream().skip(10).filter(s -> s.is(Items.OAK_PLANKS)).mapToInt(ItemStack::getCount).sum() == 4);
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.windowId = 0;
        a.expect("Mauszeiger zurueck ins Inventar", () -> a.count(Items.OAK_LOG) == 4 && a.count(Items.OAK_PLANKS) == 4);
        var oven = ground.east(4);
        a.give(37, stack(Items.FURNACE, 1));
        a.hold(1);
        a.use(oven, Direction.UP);
        a.expect("Ofen steht", () -> a.is(oven.above(), Blocks.FURNACE));
        a.give(37, stack(Items.RAW_IRON, 2));
        a.give(38, stack(Items.COAL, 1));
        a.hold(5);
        a.use(oven.above(), Direction.UP);
        a.expect("Ofen offen", () -> a.menu == MenuType.FURNACE && a.window.size() == 39);
        a.click(31, 0, ContainerInput.QUICK_MOVE, Map.of());
        a.click(32, 0, ContainerInput.QUICK_MOVE, Map.of());
        a.expect("Ofen brennt", () -> a.last(ClientboundContainerSetDataPacket.class, p -> p.getId() == 2 && p.getValue() > 5) != null && a.block(oven.above()).getValue(AbstractFurnaceBlock.LIT));
        boolean smelted = a.await(() -> a.window.get(2).is(Items.IRON_INGOT), 14000);
        check(smelted, "Eisen geschmolzen");
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.windowId = 0;

        OUT.println("Speichern und Wiederkommen");
        a.give(39, blade);
        a.command("tp 40.5 " + y + " 8.5");
        a.expect("Versetzt", () -> Math.abs(a.pos.x - 40.5) < 0.01);
        a.await(() -> a.chunks.containsKey(ChunkPos.pack(7, 0)), 5000);
        check(a.chunks.containsKey(ChunkPos.pack(7, 0)) && !a.chunks.containsKey(ChunkPos.pack(-5, 0)), "Chunks wandern mit");
        Thread.sleep(200);
        a.connection.disconnect(Component.literal("bis gleich"));
        CLIENTS.remove(a);
        Thread.sleep(200);
        var again = join(host, port, "Pruefer", 5);
        enter(again);
        check(Math.abs(again.pos.x - 40.5) < 0.01 && again.mode == GameType.CREATIVE, "Ort und Modus erhalten");
        check(again.encode(again.inventory[39]).equals(a.encode(blade)), "Schwert mit allen Eigenschaften erhalten: " + again.encode(again.inventory[39]));
        again.use(ground.east(4).above(), Direction.UP);
        // Sonst waechst oder verdorrt zwischen Speichern und Vergleichen noch Gras.
        again.command("gamerule random_tick_speed 0");
        again.expect("Wachstum angehalten", () -> again.told("random_tick_speed"));
        Thread.sleep(200);
        again.command("save-all");
        again.expect("Speichern bestaetigt", () -> again.told("Speichere"));
        Thread.sleep(700);
        save(Path.of(world), again);
        summary(again, a);
    }

    /** Einzelner Spieler im Ueberlebensmodus. */
    static void life(String host, int port) throws Exception {
        var a = join(host, port, "Pruefer", 4);
        enter(a);
        var feet = BlockPos.containing(a.pos);
        int y = feet.getY();
        var ground = new BlockPos(feet.getX() + 2, y - 1, feet.getZ() + 2);
        var home = a.pos;

        OUT.println("Abbauen und Aufsammeln");
        a.hold(0);
        var dirt = ground.west(2).south(1);
        int start = a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, dirt);
        Thread.sleep(500);
        a.action(ServerboundPlayerActionPacket.Action.ABORT_DESTROY_BLOCK, dirt);
        Thread.sleep(700);
        a.action(ServerboundPlayerActionPacket.Action.STOP_DESTROY_BLOCK, dirt);
        a.expect("Abbruch und verfruehtes Ende lassen den Block stehen", () -> a.acked == a.sequence && !a.block(dirt).isAir() && a.acked > start);
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, dirt);
        Thread.sleep(300);
        a.action(ServerboundPlayerActionPacket.Action.CHANGE_DESTROY_DIRECTION, dirt);
        check(!a.block(dirt).isAir(), "Grasblock braucht Zeit");
        Thread.sleep(700);
        int done = a.action(ServerboundPlayerActionPacket.Action.STOP_DESTROY_BLOCK, dirt);
        a.expect("Grasblock von Hand abgebaut", () -> a.acked >= done && a.block(dirt).isAir());
        a.expect("Beute erscheint", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.ITEM));
        a.command("tp " + (dirt.getX() + 0.5) + " " + (y - 1) + " " + (dirt.getZ() + 0.5));
        a.expect("Erde eingesammelt", () -> a.count(Items.DIRT) == 1 && a.got(ClientboundTakeItemEntityPacket.class));
        a.command("tp " + home.x + " " + home.y + " " + home.z);

        OUT.println("Haende und Taschen");
        a.command("clear");
        a.command("give @s golden_apple 3");
        a.expect("Gegenstaende erhalten", () -> a.inventory[36].is(Items.GOLDEN_APPLE) && a.inventory[36].getCount() == 3);
        a.action(ServerboundPlayerActionPacket.Action.DROP_ITEM, BlockPos.ZERO);
        a.expect("Einen weggeworfen", () -> a.inventory[36].getCount() == 2);
        a.action(ServerboundPlayerActionPacket.Action.SWAP_ITEM_WITH_OFFHAND, BlockPos.ZERO);
        a.expect("In die Zweithand genommen", () -> a.inventory[45].is(Items.GOLDEN_APPLE) && a.inventory[36].isEmpty());
        a.action(ServerboundPlayerActionPacket.Action.SWAP_ITEM_WITH_OFFHAND, BlockPos.ZERO);
        a.expect("Und zurueck", () -> a.inventory[36].getCount() == 2);
        a.send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++a.sequence, a.yaw, a.pitch));
        Thread.sleep(600);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        Thread.sleep(1300);
        check(a.inventory[36].getCount() == 2, "Abgebrochenes Essen verbraucht nichts");
        a.send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++a.sequence, a.yaw, a.pitch));
        a.expect("Gegessen", () -> a.inventory[36].getCount() == 1 && a.last(ClientboundEntityEventPacket.class, p -> true) != null);
        a.expect("Wirkung sichtbar", () -> a.last(ClientboundUpdateMobEffectPacket.class, p -> p.getEntityId() == a.entityId) != null);
        a.action(ServerboundPlayerActionPacket.Action.DROP_ALL_ITEMS, BlockPos.ZERO);
        a.expect("Alles weggeworfen", () -> a.inventory[36].isEmpty());

        OUT.println("Fallen und Bewegungspruefung");
        a.command("effect clear");
        a.command("effect give @s instant_health 1 4");
        float before = a.health;
        a.command("tp " + home.x + " " + (y + 10) + " " + home.z);
        a.expect("Oben", () -> a.pos.y == y + 10);
        a.fall(y);
        a.expect("Fallschaden: " + before + " -> " + a.health, () -> a.health < before && a.health > 0 && a.got(ClientboundDamageEventPacket.class));
        a.log.clear();
        var honest = a.pos;
        a.pos = honest.add(25, 0, 0);
        a.send(new ServerboundMovePlayerPacket.Pos(a.pos, true, false));
        a.expect("Sprung ueber 25 Bloecke wird zurueckgesetzt", () -> a.got(ClientboundPlayerPositionPacket.class) && a.pos.distanceTo(honest) < 0.01);
        a.command("setblock " + (feet.getX() + 1) + " " + y + " " + feet.getZ() + " stone");
        a.command("setblock " + (feet.getX() + 1) + " " + (y + 1) + " " + feet.getZ() + " stone");
        var wall = new BlockPos(feet.getX() + 1, y, feet.getZ());
        a.expect("Mauer steht", () -> a.is(wall.above(), Blocks.STONE));
        a.log.clear();
        a.walk(0.21, 0, 4);
        a.expect("Durch die Mauer geht es nicht", () -> a.got(ClientboundPlayerPositionPacket.class) && a.pos.x < wall.getX());
        a.command("setblock " + (feet.getX() + 12) + " " + y + " " + feet.getZ() + " stone");
        var far = new BlockPos(feet.getX() + 12, y, feet.getZ());
        a.expect("Ferner Block steht", () -> a.is(far, Blocks.STONE));
        a.command("give @s stone 5");
        a.expect("Steine erhalten", () -> a.count(Items.STONE) == 5);
        int reach = a.use(far, Direction.UP);
        a.expect("Ausser Reichweite wird nichts gesetzt", () -> a.acked >= reach && a.block(far.above()).isAir() && a.count(Items.STONE) == 5);
        int inside = a.use(feet.below(), Direction.UP);
        a.expect("In sich selbst baut niemand", () -> a.acked >= inside && a.block(feet).isAir());

        OUT.println("Wasser, Pflanzen und Nacht");
        a.command("clear");
        a.command("setblock " + wall.getX() + " " + y + " " + wall.getZ() + " air");
        a.command("setblock " + wall.getX() + " " + (y + 1) + " " + wall.getZ() + " air");
        a.command("give @s water_bucket");
        a.expect("Eimer erhalten", () -> a.inventory[36].is(Items.WATER_BUCKET));
        a.look(-45, 60);
        a.useAt(ground);
        a.expect("Wasser ausgeschuettet", () -> a.is(ground.above(), Blocks.WATER) && a.inventory[36].is(Items.BUCKET));
        a.expect("Wasser fliesst in das gegrabene Loch", () -> a.is(dirt, Blocks.WATER) && !a.is(ground.above().east(1), Blocks.WATER));
        a.useAt(ground.above());
        a.expect("Wasser wieder aufgenommen", () -> a.inventory[36].is(Items.WATER_BUCKET));
        a.expect("Das restliche Wasser versiegt", () -> a.block(ground.above().west(1)).isAir());
        a.command("clear");
        a.command("give @s bone_meal 8");
        a.expect("Knochenmehl erhalten", () -> a.count(Items.BONE_MEAL) == 8);
        a.use(ground, Direction.UP);
        a.expect("Gras spriesst", () -> a.count(Items.BONE_MEAL) == 7 && a.last(ClientboundLevelEventPacket.class, p -> p.getType() == 1505) != null);
        a.command("clear");
        a.command("give @s red_bed");
        a.command("time set 14000");
        a.expect("Bett erhalten", () -> BuiltInRegistries.ITEM.getKey(a.inventory[36].getItem()).getPath().equals("red_bed"));
        a.look(0, 40);
        var bed = feet.north(2).below();
        // Auf Blumen vom Knochenmehl stuende das Bett nicht.
        a.command("fill " + (feet.getX() - 2) + " " + y + " " + (feet.getZ() - 4) + " " + (feet.getX() + 2) + " " + y + " " + (feet.getZ() + 1) + " air");
        a.await(() -> a.block(bed.above()).isAir() && a.block(bed.above().south()).isAir(), 2000);
        a.use(bed, Direction.UP);
        a.expect("Bett steht", () -> a.block(bed.above()).getBlock() instanceof BedBlock);
        a.log.clear();
        a.use(bed.above(), Direction.UP);
        a.expect("Schlaeft", () -> a.last(ClientboundSetEntityDataPacket.class, p -> p.packedItems().stream().anyMatch(v -> v.value() == Pose.SLEEPING)) != null);
        a.await(() -> a.last(ClientboundAnimatePacket.class, p -> true) != null, 9000);
        check(a.last(ClientboundAnimatePacket.class, p -> true) != null, "Aufgewacht");
        summary(a);
    }

    /** Zwei Spieler: sehen, kaempfen, sterben, sprengen, gehen. */
    static void duel(String host, int port) throws Exception {
        var a = join(host, port, "Pruefer", 5);
        enter(a);
        var feet = BlockPos.containing(a.pos);
        int y = feet.getY();
        var ground = new BlockPos(feet.getX() + 2, y - 1, feet.getZ() + 2);
        OUT.println("Zu zweit");
        var b = join(host, port, "Gegner", 4);
        enter(b);
        a.expect("A sieht B", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.PLAYER && e.getId() == b.entityId));
        b.expect("B sieht A", () -> b.entities.containsKey(a.entityId));
        a.command("tp Gegner Pruefer");
        b.expect("B steht bei A", () -> b.pos.distanceTo(a.pos) < 0.1);
        b.walk(0.2, 0, 10);
        a.expect("A sieht die Bewegung", () -> a.last(ClientboundMoveEntityPacket.class, ClientboundMoveEntityPacket::hasPosition) != null);
        b.send(new ServerboundAttackPacket(a.entityId));
        b.send(ServerboundPunchPacket.INSTANCE);
        a.expect("A nimmt Schaden", () -> a.health > 0 && a.health < 20 && a.got(ClientboundDamageEventPacket.class));
        a.expect("A wird zurueckgestossen", () -> a.last(ClientboundSetEntityMotionPacket.class, p -> p.id() == a.entityId && p.movement().length() > 0.1) != null);
        a.expect("A sieht den Schlag", () -> a.last(ClientboundSwingAnimationPacket.class, p -> p.entityId() == b.entityId) != null);
        b.use(ground, Direction.UP);
        b.command("gamemode creative");
        b.expect("B darf keine Befehle nutzen", () -> b.told("Berechtigung"));

        OUT.println("Tod und Wiedereinstieg");
        a.command("kill @s");
        a.expect("Todesmeldung", () -> a.last(ClientboundPlayerCombatKillPacket.class, p -> p.message().getString().contains("Pruefer")) != null);
        OUT.println("  Meldung: " + a.last(ClientboundPlayerCombatKillPacket.class, p -> true).message().getString());
        b.expect("B sieht das Sterben", () -> b.got(ClientboundEntityEventPacket.class));
        a.log.clear();
        a.send(new ServerboundClientCommandPacket(ServerboundClientCommandPacket.Action.PERFORM_RESPAWN));
        a.expect("Wieder am Leben", () -> a.got(ClientboundRespawnPacket.class) && a.got(ClientboundPlayerPositionPacket.class) && a.health == 20);

        OUT.println("Sprengung");
        a.command("gamemode creative");
        a.expect("Kreativmodus", () -> a.mode == GameType.CREATIVE);
        a.command("tp Gegner ~ ~ ~8");
        a.log.clear();
        var bomb = new BlockPos(BlockPos.containing(a.pos).getX() + 3, y - 1, BlockPos.containing(a.pos).getZ());
        a.give(36, stack(Items.TNT, 1));
        a.give(37, stack(Items.FLINT_AND_STEEL, 1));
        a.hold(0);
        a.use(bomb, Direction.UP);
        a.expect("Sprengstoff steht", () -> a.is(bomb.above(), Blocks.TNT));
        a.hold(1);
        a.use(bomb.above(), Direction.UP);
        a.expect("Sprengstoff brennt", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.TNT));
        boolean boom = a.await(() -> a.got(ClientboundExplodePacket.class), 6000);
        check(boom && a.block(bomb).isAir(), "Explosion reisst ein Loch");
        a.command("setblock " + (bomb.getX()) + " " + (y + 6) + " " + bomb.getZ() + " sand");
        a.expect("Sand faellt", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.FALLING_BLOCK) || a.is(bomb.below(1), Blocks.SAND));

        a.connection.disconnect(Component.literal("bis gleich"));
        CLIENTS.remove(a);
        b.expect("B sieht A gehen", () -> b.got(ClientboundPlayerInfoRemovePacket.class) && b.told("verlassen") && !b.entities.containsKey(a.entityId));
        var again = join(host, port, "Pruefer", 5);
        enter(again);
        again.command("kick Gegner Genug geprüft");
        b.await(() -> b.closed != null, 3000);
        check(b.closed != null && b.closed.contains("Genug geprüft"), "B wurde getrennt: " + b.closed);
        summary(again, a, b);
    }

    /** Wirkungen und Geschosse. Sollwerte stammen aus den Klassen des Clients. */
    static void magic(String host, int port) throws Exception {
        var a = join(host, port, "Pruefer", 5);
        enter(a);
        var b = join(host, port, "Ziel", 5);
        enter(b);
        var home = a.pos;
        int y = BlockPos.containing(home).getY();
        a.expect("A sieht B", () -> a.entities.containsKey(b.entityId));

        OUT.println("Alle Wirkungen und ihre Zuschlaege");
        var wrong = new TreeSet<String>();
        int[] compared = {0, 0};
        for (var effect : BuiltInRegistries.MOB_EFFECT) {
            if (effect.isInstantaneous()) continue;
            var holder = BuiltInRegistries.MOB_EFFECT.wrapAsHolder(effect);
            String name = BuiltInRegistries.MOB_EFFECT.getKey(effect).getPath();
            a.log.clear();
            a.command("effect give @s " + name + " 30 1");
            boolean told = a.await(() -> a.effect(holder) != null && a.shown(a.entityId, 10) != null, 3000);
            if (!told || a.effect(holder).getEffectAmplifier() != 1 || a.effect(holder).getEffectDurationTicks() != 600) {
                wrong.add(name + " kommt nicht an");
                continue;
            }
            compared[0]++;
            effect.createModifiers(1, (attribute, modifier) -> {
                if (!attribute.value().isClientSyncable()) return;
                compared[1]++;
                var found = new ArrayList<AttributeModifier>();
                synchronized (a.log) {
                    for (var p : a.log) if (p instanceof ClientboundUpdateAttributesPacket u) for (var v : u.getValues()) if (v.attribute().equals(attribute)) {
                        found.clear();
                        found.addAll(v.modifiers());
                    }
                }
                boolean same = found.stream().anyMatch(m -> m.id().equals(modifier.id()) && m.operation() == modifier.operation() && Math.abs(m.amount() - modifier.amount()) < 1e-6);
                if (!same) wrong.add(name + ": " + modifier + " statt " + found);
            });
            var colors = (List<?>) a.shown(a.entityId, 10);
            if (colors.size() != 1) wrong.add(name + " zeigt " + colors.size() + " Teilchenarten");
            a.command("effect clear @s " + name);
            if (!a.await(() -> a.got(ClientboundRemoveMobEffectPacket.class) && ((List<?>) a.shown(a.entityId, 10)).isEmpty(), 3000)) wrong.add(name + " bleibt");
        }
        check(wrong.isEmpty(), compared[0] + " Wirkungen und " + compared[1] + " Zuschlaege stimmen mit dem Client ueberein" + (wrong.isEmpty() ? "" : ", ausser " + wrong));

        OUT.println("Speisen und Traenke");
        a.command("effect give @s instant_health 1 4");
        a.take("golden_apple 2", Items.GOLDEN_APPLE);
        a.log.clear();
        a.useItem();
        a.expect("Goldener Apfel: Regeneration und zusaetzliche Herzen", () -> a.effect(MobEffects.REGENERATION) != null
            && a.effect(MobEffects.REGENERATION).getEffectAmplifier() == 1 && a.effect(MobEffects.ABSORPTION) != null && Float.valueOf(4).equals(a.shown(a.entityId, 17)));
        a.command("effect give Ziel strength 60 4");
        a.command("tp Ziel Pruefer");
        b.expect("B steht bei A", () -> b.pos.distanceTo(a.pos) < 0.1);
        Thread.sleep(900);
        a.log.clear();
        b.send(new ServerboundAttackPacket(a.entityId));
        a.expect("Staerke V trifft fuer 16: erst die zusaetzlichen, dann echte Herzen", () -> Float.valueOf(0).equals(a.shown(a.entityId, 17)) && a.health == 8);
        a.command("effect clear Ziel");
        a.command("effect clear");
        a.take("milk_bucket", Items.MILK_BUCKET);
        a.log.clear();
        a.command("effect give @s poison infinite");
        a.command("effect give @s invisibility 60");
        a.expect("Unsichtbar fuer andere", () -> b.shown(a.entityId, 0) instanceof Byte flags && (flags & 0x20) != 0);
        a.expect("Gift schadet", () -> a.effect(MobEffects.POISON) != null && a.effect(MobEffects.POISON).getEffectDurationTicks() == -1 && a.got(ClientboundDamageEventPacket.class));
        a.log.clear();
        a.useItem();
        a.expect("Milch hebt alles auf", () -> a.inventory[36].is(Items.BUCKET) && a.last(ClientboundRemoveMobEffectPacket.class, p -> p.effect().equals(MobEffects.POISON)) != null);
        a.expect("Wieder sichtbar", () -> b.shown(a.entityId, 0) instanceof Byte flags && (flags & 0x20) == 0);
        a.take("potion[potion_contents=swiftness]", Items.POTION);
        check(a.inventory[36].getOrDefault(DataComponents.POTION_CONTENTS, PotionContents.EMPTY).is(Potions.SWIFTNESS), "Trank der Schnelligkeit");
        a.log.clear();
        a.useItem();
        a.expect("Trank wirkt drei Minuten und laesst die Flasche zurueck", () -> a.effect(MobEffects.SPEED) != null && a.effect(MobEffects.SPEED).getEffectDurationTicks() == 3600
            && a.inventory[36].is(Items.GLASS_BOTTLE));
        a.command("effect give @s speed 30 4");
        a.expect("Tempo V", () -> a.effect(MobEffects.SPEED).getEffectAmplifier() == 4);
        a.log.clear();
        a.walk(0, -0.55, 20);
        check(!a.got(ClientboundPlayerPositionPacket.class), "Mit Tempo V darf man schneller laufen");
        a.command("effect clear");
        a.command("effect give @s instant_health 1 4");
        a.command("tp " + home.x + " " + home.y + " " + home.z);
        a.expect("Wieder am Anfang und gesund", () -> a.pos.distanceTo(home) < 0.01 && a.health == 20);

        OUT.println("Pfeil und Bogen");
        a.command("tp Ziel ~ ~ ~10");
        b.expect("B steht zehn Bloecke entfernt", () -> Math.abs(b.pos.z - a.pos.z - 10) < 0.01);
        a.take("bow", Items.BOW);
        a.look(0, 0);
        a.log.clear();
        a.useItem();
        Thread.sleep(300);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        Thread.sleep(200);
        check(a.entities.values().stream().noneMatch(e -> e.getType() == EntityTypes.ARROW), "Ohne Pfeile kein Schuss");
        a.command("give @s arrow 5");
        a.expect("Pfeile erhalten", () -> a.count(Items.ARROW) == 5);
        b.log.clear();
        a.useItem();
        Thread.sleep(1200);
        b.expect("B sieht das Spannen", () -> b.shown(a.entityId, 8) instanceof Byte flags && (flags & 1) == 1);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        a.expect("Pfeil fliegt und kennt seinen Schuetzen", () -> a.last(ClientboundAddEntityPacket.class, p -> p.getType() == EntityTypes.ARROW && p.getData() == a.entityId
            && Math.abs(p.getMovement().length() - 3) < 0.15) != null);
        a.expect("Voll gespannt ist der Treffer kritisch", () -> b.health >= 10 && b.health <= 14);
        a.expect("Trefferklang beim Schuetzen", () -> a.last(ClientboundGameEventPacket.class, p -> p.getEvent() == ClientboundGameEventPacket.PLAY_ARROW_HIT_SOUND) != null);
        OUT.println("  Schaden: " + (20 - b.health));
        a.expect("Ein Pfeil verbraucht, der Bogen abgenutzt", () -> a.count(Items.ARROW) == 4 && a.inventory[36].getDamageValue() == 1);
        a.expect("Der Pfeil ist weg", () -> a.entities.values().stream().noneMatch(e -> e.getType() == EntityTypes.ARROW));
        a.look(90, 40);
        a.log.clear();
        a.useItem();
        Thread.sleep(600);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        a.expect("Pfeil steckt im Boden", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.ARROW && Boolean.TRUE.equals(a.shown(e.getId(), 10))));
        var arrow = a.entities.values().stream().filter(e -> e.getType() == EntityTypes.ARROW).findFirst().orElseThrow();
        var rest = a.last(ClientboundEntityPositionSyncPacket.class, p -> p.id() == arrow.getId()).position().endPosition();
        check(a.count(Items.ARROW) == 3 && Math.abs(rest.y - y) < 0.1 && rest.x < a.pos.x - 0.5, "Er steckt an der Oberflaeche: " + rest);
        a.command("tp " + rest.x + " " + y + " " + rest.z);
        a.expect("Und laesst sich aufheben", () -> a.count(Items.ARROW) == 4 && a.last(ClientboundTakeItemEntityPacket.class, p -> p.getItemId() == arrow.getId()) != null && !a.entities.containsKey(arrow.getId()));

        OUT.println("Geworfenes");
        a.command("tp " + home.x + " " + home.y + " " + home.z);
        a.expect("Zurueck", () -> a.pos.distanceTo(home) < 0.01);
        a.take("snowball 3", Items.SNOWBALL);
        a.look(0, -5);
        a.log.clear();
        float healthy = b.health;
        a.useItem();
        a.expect("Schneeball fliegt und zerplatzt an B", () -> a.last(ClientboundAddEntityPacket.class, p -> p.getType() == EntityTypes.SNOWBALL && p.getData() == a.entityId) != null
            && a.last(ClientboundEntityEventPacket.class, p -> true) != null && a.count(Items.SNOWBALL) == 2);
        check(b.health >= healthy, "Er tut nicht weh");
        var bottle = PotionContents.createItemStack(Items.SPLASH_POTION, Potions.STRONG_HEALING).get(DataComponents.POTION_CONTENTS);
        a.take("splash_potion[potion_contents=strong_healing]", Items.SPLASH_POTION);
        a.command("tp Ziel Pruefer");
        b.expect("B steht bei A", () -> b.pos.distanceTo(a.pos) < 0.1);
        a.command("effect give Ziel instant_health 1 4");
        b.expect("B gesund", () -> b.health == 20);
        a.command("effect give Ziel instant_damage 1 1");
        b.expect("B verletzt", () -> b.health == 8);
        float weak = b.health;
        a.look(0, 90);
        a.log.clear();
        a.useItem();
        a.expect("Trank zerbricht in der Farbe, die der Client berechnet", () -> a.last(ClientboundLevelEventPacket.class, p -> p.getType() == 2007 && p.getData() == bottle.getColor()) != null);
        b.expect("Und heilt B von " + weak, () -> b.health >= Math.min(20, weak + 7));
        a.take("splash_potion[potion_contents=long_fire_resistance]", Items.SPLASH_POTION);
        a.log.clear();
        a.useItem();
        a.expect("Feuerschutz wirkt nach Abstand", () -> a.effect(MobEffects.FIRE_RESISTANCE) != null && a.effect(MobEffects.FIRE_RESISTANCE).getEffectDurationTicks() > 7000);
        OUT.println("  Dauer: " + a.effect(MobEffects.FIRE_RESISTANCE).getEffectDurationTicks() + " von 9600 Ticks");
        a.log.clear();
        a.command("setblock ~ ~ ~ lava");
        Thread.sleep(700);
        check(a.health == 20 && !a.got(ClientboundDamageEventPacket.class) && a.shown(a.entityId, 0) instanceof Byte flags && (flags & 1) != 0, "Lava zuendet an, schadet aber nicht");
        a.command("setblock ~ ~ ~ water");
        a.expect("Wasser loescht", () -> a.shown(a.entityId, 0) instanceof Byte flags && (flags & 1) == 0);
        a.command("setblock ~ ~ ~ air");
        a.command("effect clear");
        a.command("effect clear Ziel");
        Thread.sleep(200);
        a.command("tp Ziel ~8 ~ ~");
        a.take("experience_bottle", Items.EXPERIENCE_BOTTLE);
        a.look(0, 90);
        a.log.clear();
        a.useItem();
        a.expect("Erfahrung aus der Flasche", () -> a.last(ClientboundSetExperiencePacket.class, p -> p.getTotalExperience() >= 3 && p.getTotalExperience() <= 11) != null);
        a.command("effect give @s water_breathing 5");
        a.command("effect give @s instant_health 1 4");
        a.take("ender_pearl 2", Items.ENDER_PEARL);
        a.await(() -> a.health == 20, 2000);
        a.look(0, -20);
        a.log.clear();
        a.useItem();
        a.useItem();
        a.expect("Perle geworfen, die zweite ist gesperrt", () -> a.last(ClientboundCooldownPacket.class, p -> p.duration() == 20 && p.cooldownGroup().getPath().equals("ender_pearl")) != null);
        a.expect("Zum Aufschlag versetzt", () -> a.pos.z > home.z + 10 && Math.abs(a.pos.y - y) < 0.3);
        a.expect("Das kostet fuenf Lebenspunkte", () -> a.health >= 15 && a.health < 17 && a.last(ClientboundDamageEventPacket.class, p -> p.sourceType().is(net.minecraft.world.damagesource.DamageTypes.ENDER_PEARL)) != null);
        OUT.println("  Gesundheit: " + a.health);
        check(a.count(Items.ENDER_PEARL) == 1, "Nur eine Perle verbraucht, Landung bei " + a.pos);

        OUT.println("Tod durch einen Pfeil");
        a.command("tp " + home.x + " " + home.y + " " + home.z);
        a.command("tp Ziel " + home.x + " " + home.y + " " + (home.z + 6));
        a.command("effect give Ziel speed infinite 2");
        a.command("effect give Ziel instant_damage 1 1");
        b.expect("Ziel geschwaecht", () -> b.health > 0 && b.health <= 10);
        a.take("bow", Items.BOW);
        a.command("enchant @s power 5");
        a.command("enchant @s flame 1");
        a.command("give @s arrow 5");
        a.expect("Bogen verzaubert", () -> a.inventory[36].isEnchanted() && a.count(Items.ARROW) == 5);
        a.look(0, 0);
        b.log.clear();
        a.useItem();
        Thread.sleep(1200);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        b.expect("Staerke V erlegt mit einem Schuss", () -> b.got(ClientboundPlayerCombatKillPacket.class));
        String message = b.last(ClientboundPlayerCombatKillPacket.class, p -> true).message().getString();
        check(message.equals("Ziel was shot by Pruefer"), "Todesmeldung: " + message);
        b.log.clear();
        b.send(new ServerboundClientCommandPacket(ServerboundClientCommandPacket.Action.PERFORM_RESPAWN));
        b.expect("Nach dem Tod ohne Wirkung", () -> b.got(ClientboundRespawnPacket.class) && b.health == 20 && !b.got(ClientboundUpdateMobEffectPacket.class));
        summary(a, b);
    }

    static void summary(Client... clients) {
        var all = new TreeMap<String, Integer>();
        for (var client : clients) client.seen.forEach((k, v) -> all.merge(k.replace("Clientbound", "").replace("Packet", ""), v, Integer::sum));
        OUT.println("Dekodierte Pakete: " + all);
    }

    /** Reist durch natuerliches Gelaende und dekodiert dabei moeglichst viele Chunks. */
    static void tour(String host, int port, int wanted) throws Exception {
        OUT.println("Rundreise");
        var a = join(host, port, "Reisender", 8);
        enter(a);
        a.command("gamemode spectator");
        a.expect("Zuschauermodus", () -> a.mode == GameType.SPECTATOR);
        var kinds = new TreeSet<String>();
        var biomes = new TreeSet<String>();
        var done = new HashSet<Long>();
        long start = System.nanoTime();
        for (int stop = 1; done.size() < wanted && a.closed == null; stop++) {
            for (var entry : a.chunks.entrySet()) {
                if (!done.add(entry.getKey())) continue;
                for (var section : entry.getValue()) {
                    section.getStates().getAll(s -> kinds.add(BuiltInRegistries.BLOCK.getKey(s.getBlock()).getPath()));
                    section.getBiomes().getAll(h -> biomes.add(h.getRegisteredName()));
                }
            }
            double angle = stop * 2.4, distance = 300 * Math.sqrt(stop);
            a.command("tp " + (int) (Math.cos(angle) * distance) + " 120 " + (int) (Math.sin(angle) * distance));
            a.await(() -> false, 150);
            a.await(() -> a.chunks.size() >= 289, 6000);
        }
        double seconds = (System.nanoTime() - start) / 1e9;
        check(done.size() >= wanted, done.size() + " Chunks in " + String.format("%.1f", seconds) + " s geprueft, " + a.bytesInChunks / Math.max(1, done.size()) + " Bytes je Chunk");
        OUT.println("  " + kinds.size() + " Blockarten: " + kinds);
        OUT.println("  " + biomes.size() + " Biome: " + biomes);
        summary(a);
    }

    /** Verschluesselte Anmeldung gegen eine Attrappe des Anmeldedienstes auf dem Anschluss `port + 1000`. */
    static void crypto(String host, int port) throws Exception {
        OUT.println("Verschluesselte Anmeldung");
        var asked = new ConcurrentLinkedQueue<String>();
        var service = com.sun.net.httpserver.HttpServer.create(new InetSocketAddress("127.0.0.1", port + 1000), 0);
        service.createContext("/session/minecraft/hasJoined", exchange -> {
            asked.add(exchange.getRequestURI().getQuery());
            boolean known = exchange.getRequestURI().getQuery().contains("username=Bekannt&");
            byte[] body = known ? """
                {"id":"0123456789abcdef0123456789abcdef","name":"Bekannt","properties":[{"name":"textures","value":"QUJD","signature":"REVG"}]}
                """.getBytes() : new byte[0];
            exchange.sendResponseHeaders(known ? 200 : 204, known ? body.length : -1);
            if (known) exchange.getResponseBody().write(body);
            exchange.close();
        });
        service.start();
        var b = join(host, port, "Bekannt", 3);
        enter(b);
        check(asked.contains("username=Bekannt&serverId=" + b.serverHash), "Pruefsumme der Sitzung stimmt mit der des Clients ueberein");
        check(b.profile.id().toString().equals("01234567-89ab-cdef-0123-456789abcdef"), "Kennung vom Anmeldedienst: " + b.profile.id());
        check(b.profile.properties().get("textures").stream().anyMatch(p -> p.value().equals("QUJD") && "REVG".equals(p.signature())), "Aussehen vom Anmeldedienst");
        b.send(new ServerboundChatPacket("Hallo", Instant.now(), 0L, Optional.empty(), new LastSeenMessages.Update(0, new BitSet(20), (byte) 0)));
        b.expect("Chat ueber die verschluesselte Verbindung", () -> b.told("Hallo"));
        // Wer mit einem Konto spielt, meldet einen Schluessel an und signiert damit.
        var generator = java.security.KeyPairGenerator.getInstance("RSA");
        generator.initialize(2048);
        var key = new net.minecraft.world.entity.player.ProfilePublicKey.Data(Instant.now().plusSeconds(3600), generator.generateKeyPair().getPublic(), new byte[512]);
        b.send(new net.minecraft.network.protocol.game.ServerboundChatSessionUpdatePacket(new net.minecraft.network.chat.RemoteChatSession.Data(UUID.randomUUID(), key)));
        var signature = new net.minecraft.network.chat.MessageSignature(new byte[256]);
        var seen = new LastSeenMessages.Update(0, new BitSet(20), (byte) 0);
        b.send(new ServerboundChatPacket("Mit Unterschrift", Instant.now(), 5L, Optional.of(signature), seen));
        b.expect("Signierte Nachricht", () -> b.told("Mit Unterschrift"));
        var signed = new net.minecraft.commands.arguments.ArgumentSignatures(java.util.List.of(new net.minecraft.commands.arguments.ArgumentSignatures.Entry("action", signature)));
        b.send(new net.minecraft.network.protocol.game.ServerboundChatCommandSignedPacket("me winkt", Instant.now(), 5L, signed, seen));
        b.expect("Signierter Befehl", () -> b.told("winkt"));
        b.send(new net.minecraft.network.protocol.game.ServerboundChatAckPacket(2));
        b.send(new ServerboundChatPacket("Noch da", Instant.now(), 6L, Optional.empty(), seen));
        b.expect("Danach geht das Spiel weiter", () -> b.closed == null && b.told("Noch da"));
        var a = join(host, port, "Unbekannt", 5);
        a.await(() -> a.closed != null || a.playing, 20000);
        check(!a.playing && a.closed != null && a.seen.containsKey("ClientboundLoginDisconnectPacket"), "Ablehnung kam lesbar an: " + a.closed);
    }

    /** Liest die gespeicherte Welt mit den Klassen der Installation und vergleicht sie mit dem, was der Client sieht. */
    static void save(Path original, Client client) throws Exception {
        OUT.println("Gespeicherte Welt");
        // Auf einer Kopie, denn das Oeffnen einer Regionsdatei kann sie veraendern.
        var world = Files.createTempDirectory(Path.of("").toAbsolutePath(), "welt");
        try (var files = Files.walk(original)) {
            for (var file : files.toList()) {
                var target = world.resolve(original.relativize(file).toString());
                if (Files.isDirectory(file)) Files.createDirectories(target);
                else if (!file.getFileName().toString().endsWith(".lock")) Files.copy(file, target);
            }
        }
        var ops = client.registries.createSerializationContext(NbtOps.INSTANCE);
        var root = NbtIo.readCompressed(world.resolve("level.dat"), NbtAccounter.unlimitedHeap());
        check(root.getCompound("Data").isPresent(), "level.dat lesbar");
        var region = world.resolve("dimensions/minecraft/overworld/region");
        int chunks = 0, sections = 0, compared = 0, lights = 0;
        var entities = new TreeMap<String, Integer>();
        var height = LevelHeightAccessor.create(-64, 384);
        try (var files = Files.list(region)) {
            for (Path file : files.toList()) {
                var info = new RegionStorageInfo("pruefung", Level.OVERWORLD, "chunk");
                try (var data = new RegionFile(info, file, region, false)) {
                    for (int i = 0; i < 1024; i++) {
                        String[] parts = file.getFileName().toString().split("\\.");
                        var pos = new ChunkPos(Integer.parseInt(parts[1]) * 32 + i % 32, Integer.parseInt(parts[2]) * 32 + i / 32);
                        try (var in = data.getChunkDataInputStream(pos)) {
                            if (in == null) continue;
                            var chunk = SerializableChunkData.parse(height, client.containers, NbtIo.read(in));
                            chunks++;
                            if (!chunk.chunkPos().equals(pos) || !chunk.chunkStatus().toString().contains("full") || !chunk.lightCorrect()) problem("Chunk " + pos + ": " + chunk.chunkStatus());
                            if (chunk.heightmaps().size() < 3) problem("Hoehenkarten: " + chunk.heightmaps().keySet());
                            var seen = client.chunks.get(ChunkPos.pack(pos.x(), pos.z()));
                            for (var section : chunk.sectionData()) {
                                if (section.skyLight() != null || section.blockLight() != null) lights++;
                                if (section.chunkSection() == null) continue;
                                sections++;
                                if (seen == null) continue;
                                compared++;
                                var other = seen[section.y() + 4];
                                for (int j = 0; j < 4096; j++) {
                                    var x = section.chunkSection().getBlockState(j & 15, j >> 8, j >> 4 & 15);
                                    if (x != other.getBlockState(j & 15, j >> 8, j >> 4 & 15)) { problem("Chunk " + pos + " weicht ab: " + x); break; }
                                }
                            }
                            for (var tag : chunk.blockEntities()) {
                                String id = tag.getStringOr("id", "?");
                                entities.merge(id, 1, Integer::sum);
                                for (var entry : tag.getListOrEmpty("Items")) {
                                    var parsed = ItemStack.CODEC.parse(ops, entry);
                                    if (parsed.isError()) problem("Inhalt von " + id + ": " + parsed.error().get().message());
                                }
                            }
                        }
                    }
                }
            }
        }
        check(chunks > 0 && compared > 1000, chunks + " Chunks mit " + sections + " Abschnitten gelesen, " + compared + " davon Block fuer Block verglichen, " + lights + " mit Licht");
        check(entities.size() >= 2, "Zusatzdaten: " + entities);
        try (var files = Files.list(world.resolve("players/data"))) {
            for (Path file : files.filter(f -> f.toString().endsWith(".dat")).toList()) {
                var tag = NbtIo.readCompressed(file, NbtAccounter.unlimitedHeap());
                int read = 0;
                for (var entry : tag.getListOrEmpty("Inventory")) {
                    var parsed = ItemStack.CODEC.parse(ops, entry);
                    if (parsed.isError()) problem("Gegenstand " + entry + ": " + parsed.error().get().message());
                    else if (parsed.getOrThrow().is(Items.DIAMOND_SWORD)) {
                        check(client.encode(parsed.getOrThrow()).equals(client.encode(client.inventory[39])), "Schwert in player.dat vollstaendig: " + entry);
                    }
                    read++;
                }
                check(tag.getListOrEmpty("Pos").size() == 3 && read > 0, "player.dat: " + read + " Gegenstaende gelesen");
            }
        }
    }
}
