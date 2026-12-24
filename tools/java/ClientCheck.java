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
 * Checks a running server with the protocol classes of a locally installed game version.
 *
 * Usage: play HOST PORT WORLD_FOLDER | life HOST PORT | duel HOST PORT | magic HOST PORT | tour HOST PORT CHUNKS | zoo HOST PORT | benches HOST PORT | maps HOST PORT | holders HOST PORT | bosses HOST PORT | crafts HOST PORT | gear HOST PORT | boats HOST PORT | crypto HOST PORT
 *
 * Original source code. It uses the classes of the installation only at runtime and contains nothing from them.
 */
public final class ClientCheck {
    static final List<String> PROBLEMS = Collections.synchronizedList(new ArrayList<>());
    static int checks;
    /** The game redirects System.out to its own log, hence a direct output. */
    static final java.io.PrintStream OUT = new java.io.PrintStream(new java.io.FileOutputStream(java.io.FileDescriptor.out), true, java.nio.charset.StandardCharsets.UTF_8);

    static void check(boolean ok, String what) {
        checks++;
        OUT.println((ok ? "  ok      " : "  ERROR   ") + what);
        if (!ok) PROBLEMS.add(what);
    }

    static void problem(String what) {
        OUT.println("  PROBLEM " + what);
        PROBLEMS.add(what);
    }

    /** Expected metadata per entity type: index to serializer. */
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

    /** Class behind an entity type, taken from the declaration of its constant. */
    static Class<?> entityClass(String type) throws Exception {
        var kind = EntityTypes.class.getField(type.toUpperCase(Locale.ROOT)).getGenericType();
        return (Class<?>) ((ParameterizedType) kind).getActualTypeArguments()[0];
    }

    /** A client without rendering. */
    static final class Client implements InvocationHandler {
        final String name;
        final int view;
        /** Only for the server list: accepts answers instead of evaluating them. */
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
                case "toString": return "Checker " + name;
                case "hashCode": return System.identityHashCode(this);
                case "equals": return proxy == args[0];
                case "onDisconnect":
                    closed = ((DisconnectionDetails) args[0]).reason().getString();
                    return null;
                case "createDisconnectionInfo":
                    problem(name + ": Connection drops: " + trace((Throwable) args[1]));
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
                    problem(name + ": evaluation of " + packet.getClass().getSimpleName() + ": " + trace(e));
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
                // ---- Login
                case ClientboundHelloPacket p -> {
                    var key = Crypt.generateSecretKey();
                    var publicKey = p.getPublicKey();
                    serverHash = new java.math.BigInteger(Crypt.digestData(p.getServerId(), publicKey, key)).toString(16);
                    var decrypt = Crypt.getCipher(2, key);
                    var encrypt = Crypt.getCipher(1, key);
                    OUT.println("  Keys: " + ((java.security.interfaces.RSAKey) publicKey).getModulus().bitLength() + " bits, login required: " + p.shouldAuthenticate());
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
                // ---- Configuration
                case ClientboundRegistryDataPacket p -> collector.appendContents(p.registry(), p.entries());
                case ClientboundUpdateTagsPacket p -> collector.appendTags(p.tags());
                case ClientboundSelectKnownPacks p -> {
                    var chosen = packs.trySelectingPacks(p.knownPacks());
                    if (chosen.isEmpty()) problem("The core data pack is not recognized: " + p.knownPacks());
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
                // ---- Game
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
                        if (p.items().size() != 46) problem("Own inventory with " + p.items().size() + " slots");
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
                        if (!a.attribute().value().isClientSyncable()) problem("Attribute not meant for clients: " + a.attribute());
                    }
                }
                case ClientboundCommandsPacket p -> commands = new CommandDispatcher<>(p.getRoot(
                    CommandBuildContext.simple(registries, FeatureFlags.DEFAULT_FLAGS), new ClientboundCommandsPacket.NodeBuilder<Object>() {
                        public ArgumentBuilder<Object, ?> createLiteral(String text) { return LiteralArgumentBuilder.literal(text); }
                        public ArgumentBuilder<Object, ?> createArgument(String text, ArgumentType<?> type, Identifier suggestions) {
                            if (suggestions == null || !suggestions.toString().equals("minecraft:ask_server")) problem("Suggestions: " + suggestions);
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
                layout = layout(entityClass(type));
            }
            for (var value : packet.packedItems()) {
                if (layout.get(value.id()) != value.serializer()) problem("Metadata " + value.id() + " has the wrong type");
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
                if (announced != real) problem("Section " + i + ": " + announced + " blocks reported, " + real + " present");
            }
            if (buffer.isReadable()) problem("Chunk has " + buffer.readableBytes() + " surplus bytes");
            packet.chunkData().getHeightmaps().forEach((type, data) -> {
                if (!type.sendToClient() || data.length != 37) problem("Height map " + type + " with " + data.length + " values");
            });
            packet.chunkData().forEachBlockEntityTag(packet.x(), packet.z(), (at, type, tag) -> {
                var local = sections[(at.getY() + 64) >> 4].getBlockState(at.getX() & 15, at.getY() & 15, at.getZ() & 15);
                if (!type.isValid(local)) problem("Additional data " + BuiltInRegistries.BLOCK_ENTITY_TYPE.getKey(type) + " do not match " + local);
            });
            var light = packet.lightData();
            if (light.skyYMask().cardinality() != light.skyUpdates().size() || light.blockYMask().cardinality() != light.blockUpdates().size()
                || light.skyYMask().intersects(light.emptySkyYMask()) || light.blockYMask().intersects(light.emptyBlockYMask())
                || light.skyYMask().length() > 26 || light.emptyBlockYMask().length() > 26) problem("Light masks do not match the data");
            chunks.put(ChunkPos.pack(packet.x(), packet.z()), sections);
        }

        void set(BlockPos at, BlockState state) {
            var sections = chunks.get(ChunkPos.pack(at.getX() >> 4, at.getZ() >> 4));
            if (sections == null) problem("Block change in unknown chunk at " + at);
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

        /** Like the real client: an end-of-tick packet every tick, the position every second. */
        void tick() {
            if (connection == null) return;
            connection.tick();
            if (!playing || closed != null || pos == null || !connection.isConnected()) return;
            if (++ticks % 20 == 0 && !silent) send(new ServerboundMovePlayerPacket.PosRot(pos, yaw, pitch, true, false));
            send(ServerboundClientTickEndPacket.INSTANCE);
        }

        // ---- Actions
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

        /** Falls like the real client, one position per tick. */
        void fall(double floor) throws Exception {
            double speed = 0;
            while (pos.y > floor) {
                speed = (speed - 0.08) * 0.98;
                pos = new Vec3(pos.x, Math.max(floor, pos.y + speed), pos.z);
                send(new ServerboundMovePlayerPacket.Pos(pos, pos.y == floor, false));
                Thread.sleep(50);
            }
        }

        /** Looks at a block and uses the item in the hand. */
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

        /** Uses the item in the hand in the view direction. */
        void useItem() { send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++sequence, yaw, pitch)); }

        /** Empties the pockets and puts something into the hand. */
        void take(String item, Item expected) throws Exception {
            command("clear");
            await(() -> inventory[36].isEmpty(), 2000);
            command("give @s " + item);
            if (!await(() -> inventory[36].is(expected), 3000)) problem("Not received: " + item);
            hold(0);
        }

        /** Last reported value of a metadata field. */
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

        /** Regardless of which login the registry entries belong to. */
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
                    problem("Tick rate: " + Client.trace(e));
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
            case "zoo" -> zoo(args[1], Integer.parseInt(args[2]));
            case "benches" -> benches(args[1], Integer.parseInt(args[2]));
            case "maps" -> maps(args[1], Integer.parseInt(args[2]));
            case "holders" -> holders(args[1], Integer.parseInt(args[2]));
            case "bosses" -> bosses(args[1], Integer.parseInt(args[2]));
            case "crafts" -> crafts(args[1], Integer.parseInt(args[2]));
            case "gear" -> gear(args[1], Integer.parseInt(args[2]));
            case "boats" -> boats(args[1], Integer.parseInt(args[2]));
            case "crypto" -> crypto(args[1], Integer.parseInt(args[2]));
            default -> throw new IllegalArgumentException(args[0]);
            }
        } catch (Throwable e) {
            problem("Aborted: " + Client.trace(e));
        }
        OUT.println(checks + " checks, " + PROBLEMS.size() + " problems");
        PROBLEMS.stream().distinct().limit(30).forEach(p -> OUT.println("  - " + p));
        OUT.flush();
        Runtime.getRuntime().halt(PROBLEMS.isEmpty() ? 0 : 1);
    }

    static void status(String host, int port) throws Exception {
        OUT.println("Server list");
        var answers = new ConcurrentLinkedQueue<Packet<?>>();
        var connection = Connection.connectToServer(new InetSocketAddress(host, port), EventLoopGroupHolder.remote(false), null);
        var client = new Client("Status", 2);
        client.sink = answers::add;
        client.connection = connection;
        connection.initiateServerboundStatusConnection(host, port, client.listener(ClientStatusPacketListener.class));
        connection.send(ServerboundStatusRequestPacket.INSTANCE);
        connection.send(new ServerboundPingRequestPacket(4711L));
        client.await(() -> { connection.tick(); return answers.size() == 2; }, 3000);
        check(answers.size() == 2, "Status and ping answered");
        for (var answer : answers) {
            if (answer instanceof ClientboundStatusResponsePacket p) {
                var version = p.status().version().orElseThrow();
                check(version.protocol() == SharedConstants.getCurrentVersion().protocolVersion(), "Protocol " + version.protocol() + " (" + version.name() + ")");
                p.status().favicon().ifPresent(icon -> check(icon.iconBytes().length > 60, "Icon with " + icon.iconBytes().length + " Bytes"));
                OUT.println("  Description: " + p.status().description().getString() + ", players: " + p.status().players().map(x -> x.online() + "/" + x.max()).orElse("-"));
            }
        }
        connection.disconnect(Component.literal("done"));
    }

    static void enter(Client client) throws Exception {
        boolean ok = client.await(() -> client.closed != null || client.playing && client.pos != null && client.health > 0, 15000);
        check(ok && client.closed == null, client.name + " is in the game" + (client.closed == null ? "" : ", disconnected: " + client.closed));
        if (client.closed != null) throw new IllegalStateException(client.closed);
        client.send(new ServerboundPlayerLoadedPacket());
        int wanted = (2 * client.view + 1) * (2 * client.view + 1);
        client.await(() -> client.chunks.size() >= wanted, 15000);
        check(client.chunks.size() >= wanted, client.chunks.size() + " chunks received, at least " + wanted + " expected");
    }

    static void play(String host, int port, String world) throws Exception {
        OUT.println("Login");
        var a = join(host, port, "Checker", 5);
        enter(a);
        OUT.println("  Registries: " + a.registries.listRegistryKeys().count() + ", place: " + a.pos + ", mode: " + a.mode);
        var feet = BlockPos.containing(a.pos);
        check(a.block(feet).isAir() && !a.block(feet.below()).isAir(), "stands on " + a.block(feet.below()));
        a.expect("Command list contains /gamemode", () -> a.commands != null && a.commands.getRoot().getChild("gamemode") != null);
        check(!a.commands.parse("tp 1 2 3", new Object()).getReader().canRead(), "Commands with arguments are valid");
        check(a.got(ClientboundSetDefaultSpawnPositionPacket.class) && a.got(ClientboundSetTimePacket.class) && a.got(ClientboundPlayerInfoUpdatePacket.class), "Spawn point, time and player list present");

        OUT.println("Commands and chat");
        a.command("gamemode creative");
        a.expect("Creative mode", () -> a.mode == GameType.CREATIVE && a.got(ClientboundPlayerAbilitiesPacket.class));
        a.send(new ServerboundCommandSuggestionPacket(7, "/gamemode cr"));
        a.expect("Suggestions", () -> {
            var s = a.last(ClientboundCommandSuggestionsPacket.class, p -> p.id() == 7);
            return s != null && s.start() == 10 && s.length() == 2 && s.suggestions().size() == 1 && s.suggestions().get(0).text().equals("creative");
        });
        a.send(new ServerboundChatPacket("Hello world, äöü €", Instant.now(), 0L, Optional.empty(), new LastSeenMessages.Update(0, new BitSet(20), (byte) 0)));
        a.expect("Chat", () -> a.told("<Checker> Hello world, äöü €"));
        a.command("title @s &aTitle | Subtitle");
        a.expect("Title", () -> a.got(ClientboundSetTitleTextPacket.class) && a.got(ClientboundSetSubtitleTextPacket.class) && a.got(ClientboundSetTitlesAnimationPacket.class));
        a.command("weather thunder");
        a.expect("Weather", () -> a.last(ClientboundGameEventPacket.class, p -> p.getEvent() == ClientboundGameEventPacket.RAIN_LEVEL_CHANGE && p.getParam() > 0) != null);
        a.command("weather clear");

        OUT.println("Building");
        int y = feet.getY();
        var ground = new BlockPos(feet.getX() + 2, y - 1, feet.getZ() + 2);
        a.give(36, stack(Items.STONE, 64));
        a.hold(0);
        int step = a.use(ground, Direction.UP);
        a.expect("Block placed and confirmed", () -> a.is(ground.above(), Blocks.STONE) && a.acked >= step);
        int breaking = a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());
        a.expect("Block removed in creative mode", () -> a.block(ground.above()).isAir() && a.acked >= breaking);
        a.look(180, 20);
        a.give(37, stack(Items.OAK_STAIRS, 1));
        a.hold(1);
        a.use(ground, Direction.UP);
        a.expect("Stairs face north", () -> a.is(ground.above(), Blocks.OAK_STAIRS) && a.block(ground.above()).getValue(StairBlock.FACING) == Direction.NORTH);
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());
        a.give(37, stack(Items.OAK_DOOR, 1));
        a.use(ground, Direction.UP);
        a.expect("Door with two halves", () -> a.is(ground.above(), Blocks.OAK_DOOR) && a.is(ground.above(2), Blocks.OAK_DOOR));
        a.use(ground.above(), Direction.SOUTH);
        a.expect("Door opened", () -> a.is(ground.above(), Blocks.OAK_DOOR) && a.block(ground.above()).getValue(DoorBlock.OPEN) && a.block(ground.above(2)).getValue(DoorBlock.OPEN));
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());
        a.expect("Door gone entirely", () -> a.block(ground.above()).isAir() && a.block(ground.above(2)).isAir());

        OUT.println("Sign");
        a.give(37, stack(Items.OAK_SIGN, 1));
        a.use(ground, Direction.UP);
        a.expect("Sign placed, editor opened", () -> a.is(ground.above(), Blocks.OAK_SIGN) && a.last(ClientboundOpenSignEditorPacket.class, p -> p.slot() == SignTextSlot.FRONT) != null);
        a.send(new ServerboundSignUpdatePacket(ground.above(), List.of("Line one", "two", "", "four"), SignTextSlot.FRONT));
        a.expect("Sign text arrives", () -> {
            var data = a.last(ClientboundBlockEntityDataPacket.class, p -> p.getPos().equals(ground.above()));
            if (data == null) return false;
            var sign = new SignBlockEntity(ground.above(), a.block(ground.above()));
            sign.loadWithComponents(TagValueInput.create(ProblemReporter.DISCARDING, a.registries, data.getTag()));
            var lines = sign.getText(SignTextSlot.FRONT).getMessages(false);
            return lines.get(0).getString().equals("Line one") && lines.get(3).getString().equals("four") && data.getType() == BlockEntityTypes.SIGN;
        });
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, ground.above());

        OUT.println("Containers");
        var blade = stack(Items.DIAMOND_SWORD, 1);
        blade.enchant(a.registries.lookupOrThrow(Registries.ENCHANTMENT).getOrThrow(Enchantments.SHARPNESS), 3);
        blade.set(DataComponents.CUSTOM_NAME, Component.literal("Tëst Blade").withStyle(net.minecraft.ChatFormatting.AQUA));
        a.give(38, blade);
        a.give(37, stack(Items.CHEST, 1));
        a.use(ground, Direction.UP);
        a.expect("Chest stands", () -> a.is(ground.above(), Blocks.CHEST));
        a.hold(5);
        a.use(ground.above(), Direction.UP);
        a.expect("Chest open with 63 slots", () -> a.menu == MenuType.GENERIC_9x3 && a.window.size() == 63);
        a.expect("Lid moves", () -> a.last(ClientboundBlockEventPacket.class, p -> p.getBlock() == Blocks.CHEST && p.getB1() == 1) != null);
        check(ItemStack.matches(a.window.get(56), blade), "Window shows the sword with all properties");
        a.click(56, 0, ContainerInput.QUICK_MOVE, Map.of(56, ItemStack.EMPTY, 0, blade));
        a.expect("Sword is in the chest", () -> ItemStack.matches(a.window.get(0), blade) && a.window.get(56).isEmpty());
        a.click(0, 0, ContainerInput.PICKUP, Map.of(0, ItemStack.EMPTY));
        a.expect("Sword on the cursor", () -> ItemStack.matches(a.cursor, blade) && a.window.get(0).isEmpty());
        a.click(13, 0, ContainerInput.PICKUP, Map.of());
        a.expect("Sword put down despite a wrong prediction", () -> ItemStack.matches(a.window.get(13), blade) && a.cursor.isEmpty());
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.windowId = 0;
        a.expect("Lid closes", () -> a.last(ClientboundBlockEventPacket.class, p -> true).getB1() == 0);
        a.expect("Sword no longer in the inventory", () -> a.inventory[38].isEmpty());

        OUT.println("Crafting table and furnace");
        var bench = ground.east(2);
        a.give(37, stack(Items.CRAFTING_TABLE, 1));
        a.hold(1);
        a.use(bench, Direction.UP);
        a.expect("Crafting table stands", () -> a.is(bench.above(), Blocks.CRAFTING_TABLE));
        a.give(37, stack(Items.OAK_LOG, 5));
        a.hold(5);
        a.use(bench.above(), Direction.UP);
        a.expect("Crafting table open", () -> a.menu == MenuType.CRAFTING && a.window.size() == 46);
        a.click(38, 0, ContainerInput.PICKUP, Map.of());
        a.expect("Logs picked up", () -> a.cursor.is(Items.OAK_LOG) && a.cursor.getCount() == 5);
        a.click(5, 1, ContainerInput.PICKUP, Map.of());
        a.expect("Result: 4 planks", () -> a.window.get(0).is(Items.OAK_PLANKS) && a.window.get(0).getCount() == 4 && a.cursor.getCount() == 4);
        a.click(0, 0, ContainerInput.QUICK_MOVE, Map.of());
        a.expect("Planks in the inventory, grid empty", () -> a.window.get(0).isEmpty() && a.window.get(5).isEmpty() && a.window.stream().skip(10).filter(s -> s.is(Items.OAK_PLANKS)).mapToInt(ItemStack::getCount).sum() == 4);
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.windowId = 0;
        a.expect("Cursor back into the inventory", () -> a.count(Items.OAK_LOG) == 4 && a.count(Items.OAK_PLANKS) == 4);
        var oven = ground.east(4);
        a.give(37, stack(Items.FURNACE, 1));
        a.hold(1);
        a.use(oven, Direction.UP);
        a.expect("Furnace stands", () -> a.is(oven.above(), Blocks.FURNACE));
        a.give(37, stack(Items.RAW_IRON, 2));
        a.give(38, stack(Items.COAL, 1));
        a.hold(5);
        a.use(oven.above(), Direction.UP);
        a.expect("Furnace open", () -> a.menu == MenuType.FURNACE && a.window.size() == 39);
        a.click(31, 0, ContainerInput.QUICK_MOVE, Map.of());
        a.click(32, 0, ContainerInput.QUICK_MOVE, Map.of());
        a.expect("Furnace burns", () -> a.last(ClientboundContainerSetDataPacket.class, p -> p.getId() == 2 && p.getValue() > 5) != null && a.block(oven.above()).getValue(AbstractFurnaceBlock.LIT));
        boolean smelted = a.await(() -> a.window.get(2).is(Items.IRON_INGOT), 14000);
        check(smelted, "Iron smelted");
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.windowId = 0;

        OUT.println("Saving and coming back");
        a.give(39, blade);
        a.command("tp 40.5 " + y + " 8.5");
        a.expect("Teleported", () -> Math.abs(a.pos.x - 40.5) < 0.01);
        a.await(() -> a.chunks.containsKey(ChunkPos.pack(7, 0)), 5000);
        check(a.chunks.containsKey(ChunkPos.pack(7, 0)) && !a.chunks.containsKey(ChunkPos.pack(-5, 0)), "Chunks move along");
        Thread.sleep(200);
        a.connection.disconnect(Component.literal("see you soon"));
        CLIENTS.remove(a);
        Thread.sleep(200);
        var again = join(host, port, "Checker", 5);
        enter(again);
        check(Math.abs(again.pos.x - 40.5) < 0.01 && again.mode == GameType.CREATIVE, "Place and mode preserved");
        check(again.encode(again.inventory[39]).equals(a.encode(blade)), "Sword preserved with all properties: " + again.encode(again.inventory[39]));
        again.use(ground.east(4).above(), Direction.UP);
        // Otherwise grass still grows or withers between saving and comparing.
        again.command("gamerule random_tick_speed 0");
        again.expect("Growth paused", () -> again.told("random_tick_speed"));
        Thread.sleep(200);
        again.command("save-all");
        again.expect("Saving confirmed", () -> again.told("Saving"));
        Thread.sleep(700);
        save(Path.of(world), again);
        summary(again, a);
    }

    /** Single player in survival mode. */
    static void life(String host, int port) throws Exception {
        var a = join(host, port, "Checker", 4);
        enter(a);
        var feet = BlockPos.containing(a.pos);
        int y = feet.getY();
        var ground = new BlockPos(feet.getX() + 2, y - 1, feet.getZ() + 2);
        var home = a.pos;

        OUT.println("Mining and picking up");
        a.hold(0);
        var dirt = ground.west(2).south(1);
        int start = a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, dirt);
        Thread.sleep(500);
        a.action(ServerboundPlayerActionPacket.Action.ABORT_DESTROY_BLOCK, dirt);
        Thread.sleep(700);
        a.action(ServerboundPlayerActionPacket.Action.STOP_DESTROY_BLOCK, dirt);
        a.expect("Aborting and finishing too early leave the block in place", () -> a.acked == a.sequence && !a.block(dirt).isAir() && a.acked > start);
        a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, dirt);
        Thread.sleep(300);
        a.action(ServerboundPlayerActionPacket.Action.CHANGE_DESTROY_DIRECTION, dirt);
        check(!a.block(dirt).isAir(), "Grass block takes time");
        Thread.sleep(700);
        int done = a.action(ServerboundPlayerActionPacket.Action.STOP_DESTROY_BLOCK, dirt);
        a.expect("Grass block mined by hand", () -> a.acked >= done && a.block(dirt).isAir());
        a.expect("Loot appears", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.ITEM));
        a.command("tp " + (dirt.getX() + 0.5) + " " + (y - 1) + " " + (dirt.getZ() + 0.5));
        a.expect("Dirt picked up", () -> a.count(Items.DIRT) == 1 && a.got(ClientboundTakeItemEntityPacket.class));
        a.command("tp " + home.x + " " + home.y + " " + home.z);

        OUT.println("Hands and pockets");
        a.command("clear");
        a.command("give @s golden_apple 3");
        a.expect("Items received", () -> a.inventory[36].is(Items.GOLDEN_APPLE) && a.inventory[36].getCount() == 3);
        a.action(ServerboundPlayerActionPacket.Action.DROP_ITEM, BlockPos.ZERO);
        a.expect("Threw one away", () -> a.inventory[36].getCount() == 2);
        a.action(ServerboundPlayerActionPacket.Action.SWAP_ITEM_WITH_OFFHAND, BlockPos.ZERO);
        a.expect("Moved to the off hand", () -> a.inventory[45].is(Items.GOLDEN_APPLE) && a.inventory[36].isEmpty());
        a.action(ServerboundPlayerActionPacket.Action.SWAP_ITEM_WITH_OFFHAND, BlockPos.ZERO);
        a.expect("And back", () -> a.inventory[36].getCount() == 2);
        a.send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++a.sequence, a.yaw, a.pitch));
        Thread.sleep(600);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        Thread.sleep(1300);
        check(a.inventory[36].getCount() == 2, "Aborted eating uses nothing up");
        a.send(new ServerboundUseItemPacket(InteractionHand.MAIN_HAND, ++a.sequence, a.yaw, a.pitch));
        a.expect("Eaten", () -> a.inventory[36].getCount() == 1 && a.last(ClientboundEntityEventPacket.class, p -> true) != null);
        a.expect("Effect visible", () -> a.last(ClientboundUpdateMobEffectPacket.class, p -> p.getEntityId() == a.entityId) != null);
        a.action(ServerboundPlayerActionPacket.Action.DROP_ALL_ITEMS, BlockPos.ZERO);
        a.expect("Threw everything away", () -> a.inventory[36].isEmpty());

        OUT.println("Falling and movement checks");
        a.command("effect clear");
        a.command("effect give @s instant_health 1 4");
        float before = a.health;
        a.command("tp " + home.x + " " + (y + 10) + " " + home.z);
        a.expect("Up", () -> a.pos.y == y + 10);
        a.fall(y);
        a.expect("Fall damage: " + before + " -> " + a.health, () -> a.health < before && a.health > 0 && a.got(ClientboundDamageEventPacket.class));
        a.log.clear();
        var honest = a.pos;
        a.pos = honest.add(25, 0, 0);
        a.send(new ServerboundMovePlayerPacket.Pos(a.pos, true, false));
        a.expect("Jump over 25 blocks is reset", () -> a.got(ClientboundPlayerPositionPacket.class) && a.pos.distanceTo(honest) < 0.01);
        a.command("setblock " + (feet.getX() + 1) + " " + y + " " + feet.getZ() + " stone");
        a.command("setblock " + (feet.getX() + 1) + " " + (y + 1) + " " + feet.getZ() + " stone");
        var wall = new BlockPos(feet.getX() + 1, y, feet.getZ());
        a.expect("Wall stands", () -> a.is(wall.above(), Blocks.STONE));
        a.log.clear();
        a.walk(0.21, 0, 4);
        a.expect("There is no way through the wall", () -> a.got(ClientboundPlayerPositionPacket.class) && a.pos.x < wall.getX());
        a.command("setblock " + (feet.getX() + 12) + " " + y + " " + feet.getZ() + " stone");
        var far = new BlockPos(feet.getX() + 12, y, feet.getZ());
        a.expect("Distant block stands", () -> a.is(far, Blocks.STONE));
        a.command("give @s stone 5");
        a.expect("Stones received", () -> a.count(Items.STONE) == 5);
        int reach = a.use(far, Direction.UP);
        a.expect("Nothing is placed out of reach", () -> a.acked >= reach && a.block(far.above()).isAir() && a.count(Items.STONE) == 5);
        int inside = a.use(feet.below(), Direction.UP);
        a.expect("Nobody builds inside themselves", () -> a.acked >= inside && a.block(feet).isAir());

        OUT.println("Water, plants and night");
        a.command("clear");
        a.command("setblock " + wall.getX() + " " + y + " " + wall.getZ() + " air");
        a.command("setblock " + wall.getX() + " " + (y + 1) + " " + wall.getZ() + " air");
        a.command("give @s water_bucket");
        a.expect("Bucket received", () -> a.inventory[36].is(Items.WATER_BUCKET));
        a.look(-45, 60);
        a.useAt(ground);
        a.expect("Water poured out", () -> a.is(ground.above(), Blocks.WATER) && a.inventory[36].is(Items.BUCKET));
        a.expect("Water flows into the dug hole", () -> a.is(dirt, Blocks.WATER) && !a.is(ground.above().east(1), Blocks.WATER));
        a.useAt(ground.above());
        a.expect("Water picked up again", () -> a.inventory[36].is(Items.WATER_BUCKET));
        a.expect("The remaining water dries up", () -> a.block(ground.above().west(1)).isAir());
        a.command("clear");
        a.command("give @s bone_meal 8");
        a.expect("Bone meal received", () -> a.count(Items.BONE_MEAL) == 8);
        a.use(ground, Direction.UP);
        a.expect("Grass sprouts", () -> a.count(Items.BONE_MEAL) == 7 && a.last(ClientboundLevelEventPacket.class, p -> p.getType() == 1505) != null);
        a.command("clear");
        a.command("give @s red_bed");
        a.command("time set 14000");
        a.expect("Bed received", () -> BuiltInRegistries.ITEM.getKey(a.inventory[36].getItem()).getPath().equals("red_bed"));
        a.look(0, 40);
        var bed = feet.north(2).below();
        // The bed could not stand on flowers from the bone meal.
        a.command("fill " + (feet.getX() - 2) + " " + y + " " + (feet.getZ() - 4) + " " + (feet.getX() + 2) + " " + y + " " + (feet.getZ() + 1) + " air");
        a.await(() -> a.block(bed.above()).isAir() && a.block(bed.above().south()).isAir(), 2000);
        a.use(bed, Direction.UP);
        a.expect("Bed stands", () -> a.block(bed.above()).getBlock() instanceof BedBlock);
        a.log.clear();
        a.use(bed.above(), Direction.UP);
        a.expect("Sleeping", () -> a.last(ClientboundSetEntityDataPacket.class, p -> p.packedItems().stream().anyMatch(v -> v.value() == Pose.SLEEPING)) != null);
        a.await(() -> a.last(ClientboundAnimatePacket.class, p -> true) != null, 9000);
        check(a.last(ClientboundAnimatePacket.class, p -> true) != null, "Awake");
        summary(a);
    }

    /** Two players: seeing, fighting, dying, exploding, leaving. */
    static void duel(String host, int port) throws Exception {
        var a = join(host, port, "Checker", 5);
        enter(a);
        var feet = BlockPos.containing(a.pos);
        int y = feet.getY();
        var ground = new BlockPos(feet.getX() + 2, y - 1, feet.getZ() + 2);
        OUT.println("Two players");
        var b = join(host, port, "Rival", 4);
        enter(b);
        a.expect("A sees B", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.PLAYER && e.getId() == b.entityId));
        b.expect("B sees A", () -> b.entities.containsKey(a.entityId));
        a.command("tp Rival Checker");
        b.expect("B stands next to A", () -> b.pos.distanceTo(a.pos) < 0.1);
        b.walk(0.2, 0, 10);
        a.expect("A sees the movement", () -> a.last(ClientboundMoveEntityPacket.class, ClientboundMoveEntityPacket::hasPosition) != null);
        b.send(new ServerboundAttackPacket(a.entityId));
        b.send(ServerboundPunchPacket.INSTANCE);
        a.expect("A takes damage", () -> a.health > 0 && a.health < 20 && a.got(ClientboundDamageEventPacket.class));
        a.expect("A is knocked back", () -> a.last(ClientboundSetEntityMotionPacket.class, p -> p.id() == a.entityId && p.movement().length() > 0.1) != null);
        a.expect("A sees the hit", () -> a.last(ClientboundSwingAnimationPacket.class, p -> p.entityId() == b.entityId) != null);
        b.use(ground, Direction.UP);
        b.command("gamemode creative");
        b.expect("B may not use commands", () -> b.told("permission"));

        OUT.println("Death and respawn");
        a.command("kill @s");
        a.expect("Death message", () -> a.last(ClientboundPlayerCombatKillPacket.class, p -> p.message().getString().contains("Checker")) != null);
        OUT.println("  Message: " + a.last(ClientboundPlayerCombatKillPacket.class, p -> true).message().getString());
        b.expect("B sees the death", () -> b.got(ClientboundEntityEventPacket.class));
        a.log.clear();
        a.send(new ServerboundClientCommandPacket(ServerboundClientCommandPacket.Action.PERFORM_RESPAWN));
        a.expect("Alive again", () -> a.got(ClientboundRespawnPacket.class) && a.got(ClientboundPlayerPositionPacket.class) && a.health == 20);

        OUT.println("Explosion");
        a.command("gamemode creative");
        a.expect("Creative mode", () -> a.mode == GameType.CREATIVE);
        a.command("tp Rival ~ ~ ~8");
        a.log.clear();
        var bomb = new BlockPos(BlockPos.containing(a.pos).getX() + 3, y - 1, BlockPos.containing(a.pos).getZ());
        a.give(36, stack(Items.TNT, 1));
        a.give(37, stack(Items.FLINT_AND_STEEL, 1));
        a.hold(0);
        a.use(bomb, Direction.UP);
        a.expect("TNT stands", () -> a.is(bomb.above(), Blocks.TNT));
        a.hold(1);
        a.use(bomb.above(), Direction.UP);
        a.expect("TNT is lit", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.TNT));
        boolean boom = a.await(() -> a.got(ClientboundExplodePacket.class), 6000);
        check(boom && a.block(bomb).isAir(), "Explosion tears a hole");
        a.command("setblock " + (bomb.getX()) + " " + (y + 6) + " " + bomb.getZ() + " sand");
        a.expect("Sand falls", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.FALLING_BLOCK) || a.is(bomb.below(1), Blocks.SAND));

        a.connection.disconnect(Component.literal("see you soon"));
        CLIENTS.remove(a);
        b.expect("B sees A leave", () -> b.got(ClientboundPlayerInfoRemovePacket.class) && b.told("left the game") && !b.entities.containsKey(a.entityId));
        var again = join(host, port, "Checker", 5);
        enter(again);
        again.command("kick Rival Checked enough");
        b.await(() -> b.closed != null, 3000);
        check(b.closed != null && b.closed.contains("Checked enough"), "B was disconnected: " + b.closed);
        summary(again, a, b);
    }

    /** Effects and projectiles. Expected values come from the classes of the client. */
    static void magic(String host, int port) throws Exception {
        var a = join(host, port, "Checker", 5);
        enter(a);
        var b = join(host, port, "Target", 5);
        enter(b);
        var home = a.pos;
        int y = BlockPos.containing(home).getY();
        a.expect("A sees B", () -> a.entities.containsKey(b.entityId));

        OUT.println("All effects and their modifiers");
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
                wrong.add(name + " does not arrive");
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
                if (!same) wrong.add(name + ": " + modifier + " instead of " + found);
            });
            var colors = (List<?>) a.shown(a.entityId, 10);
            if (colors.size() != 1) wrong.add(name + " shows " + colors.size() + " particle types");
            a.command("effect clear @s " + name);
            if (!a.await(() -> a.got(ClientboundRemoveMobEffectPacket.class) && ((List<?>) a.shown(a.entityId, 10)).isEmpty(), 3000)) wrong.add(name + " stays");
        }
        check(wrong.isEmpty(), compared[0] + " effects and " + compared[1] + " modifiers match the client" + (wrong.isEmpty() ? "" : ", except " + wrong));

        OUT.println("Food and potions");
        a.command("effect give @s instant_health 1 4");
        a.take("golden_apple 2", Items.GOLDEN_APPLE);
        a.log.clear();
        a.useItem();
        a.expect("Golden apple: regeneration and extra hearts", () -> a.effect(MobEffects.REGENERATION) != null
            && a.effect(MobEffects.REGENERATION).getEffectAmplifier() == 1 && a.effect(MobEffects.ABSORPTION) != null && Float.valueOf(4).equals(a.shown(a.entityId, 17)));
        a.command("effect give Target strength 60 4");
        a.command("tp Target Checker");
        b.expect("B stands next to A", () -> b.pos.distanceTo(a.pos) < 0.1);
        Thread.sleep(900);
        a.log.clear();
        b.send(new ServerboundAttackPacket(a.entityId));
        a.expect("Strength V hits for 16: first the extra hearts, then real ones", () -> Float.valueOf(0).equals(a.shown(a.entityId, 17)) && a.health == 8);
        a.command("effect clear Target");
        a.command("effect clear");
        a.take("milk_bucket", Items.MILK_BUCKET);
        a.log.clear();
        a.command("effect give @s poison infinite");
        a.command("effect give @s invisibility 60");
        a.expect("Invisible to others", () -> b.shown(a.entityId, 0) instanceof Byte flags && (flags & 0x20) != 0);
        a.expect("Poison hurts", () -> a.effect(MobEffects.POISON) != null && a.effect(MobEffects.POISON).getEffectDurationTicks() == -1 && a.got(ClientboundDamageEventPacket.class));
        a.log.clear();
        a.useItem();
        a.expect("Milk removes everything", () -> a.inventory[36].is(Items.BUCKET) && a.last(ClientboundRemoveMobEffectPacket.class, p -> p.effect().equals(MobEffects.POISON)) != null);
        a.expect("Visible again", () -> b.shown(a.entityId, 0) instanceof Byte flags && (flags & 0x20) == 0);
        a.take("potion[potion_contents=swiftness]", Items.POTION);
        check(a.inventory[36].getOrDefault(DataComponents.POTION_CONTENTS, PotionContents.EMPTY).is(Potions.SWIFTNESS), "Potion of swiftness");
        a.log.clear();
        a.useItem();
        a.expect("Potion lasts three minutes and leaves the bottle behind", () -> a.effect(MobEffects.SPEED) != null && a.effect(MobEffects.SPEED).getEffectDurationTicks() == 3600
            && a.inventory[36].is(Items.GLASS_BOTTLE));
        a.command("effect give @s speed 30 4");
        a.expect("Speed V", () -> a.effect(MobEffects.SPEED).getEffectAmplifier() == 4);
        a.log.clear();
        a.walk(0, -0.55, 20);
        check(!a.got(ClientboundPlayerPositionPacket.class), "With speed V one may run faster");
        a.command("effect clear");
        a.command("effect give @s instant_health 1 4");
        a.command("tp " + home.x + " " + home.y + " " + home.z);
        a.expect("Back at the start and healthy", () -> a.pos.distanceTo(home) < 0.01 && a.health == 20);

        OUT.println("Bow and arrow");
        a.command("tp Target ~ ~ ~10");
        b.expect("B stands ten blocks away", () -> Math.abs(b.pos.z - a.pos.z - 10) < 0.01);
        a.take("bow", Items.BOW);
        a.look(0, 0);
        a.log.clear();
        a.useItem();
        Thread.sleep(300);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        Thread.sleep(200);
        check(a.entities.values().stream().noneMatch(e -> e.getType() == EntityTypes.ARROW), "No shot without arrows");
        a.command("give @s arrow 5");
        a.expect("Arrows received", () -> a.count(Items.ARROW) == 5);
        b.log.clear();
        a.useItem();
        Thread.sleep(1200);
        b.expect("B sees the bow being drawn", () -> b.shown(a.entityId, 8) instanceof Byte flags && (flags & 1) == 1);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        a.expect("Arrow flies and knows its shooter", () -> a.last(ClientboundAddEntityPacket.class, p -> p.getType() == EntityTypes.ARROW && p.getData() == a.entityId
            && Math.abs(p.getMovement().length() - 3) < 0.15) != null);
        a.expect("Fully drawn, the hit is critical", () -> b.health >= 10 && b.health <= 14);
        a.expect("Hit sound for the shooter", () -> a.last(ClientboundGameEventPacket.class, p -> p.getEvent() == ClientboundGameEventPacket.PLAY_ARROW_HIT_SOUND) != null);
        OUT.println("  Damage: " + (20 - b.health));
        a.expect("One arrow used, the bow worn", () -> a.count(Items.ARROW) == 4 && a.inventory[36].getDamageValue() == 1);
        a.expect("The arrow is gone", () -> a.entities.values().stream().noneMatch(e -> e.getType() == EntityTypes.ARROW));
        a.look(90, 40);
        a.log.clear();
        a.useItem();
        Thread.sleep(600);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        a.expect("Arrow sticks in the ground", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.ARROW && Boolean.TRUE.equals(a.shown(e.getId(), 10))));
        var arrow = a.entities.values().stream().filter(e -> e.getType() == EntityTypes.ARROW).findFirst().orElseThrow();
        var rest = a.last(ClientboundEntityPositionSyncPacket.class, p -> p.id() == arrow.getId()).position().endPosition();
        check(a.count(Items.ARROW) == 3 && Math.abs(rest.y - y) < 0.1 && rest.x < a.pos.x - 0.5, "It sticks at the surface: " + rest);
        a.command("tp " + rest.x + " " + y + " " + rest.z);
        a.expect("And can be picked up", () -> a.count(Items.ARROW) == 4 && a.last(ClientboundTakeItemEntityPacket.class, p -> p.getItemId() == arrow.getId()) != null && !a.entities.containsKey(arrow.getId()));

        OUT.println("Thrown items");
        a.command("tp " + home.x + " " + home.y + " " + home.z);
        a.expect("Back", () -> a.pos.distanceTo(home) < 0.01);
        a.take("snowball 3", Items.SNOWBALL);
        a.look(0, -5);
        a.log.clear();
        float healthy = b.health;
        a.useItem();
        a.expect("Snowball flies and bursts on B", () -> a.last(ClientboundAddEntityPacket.class, p -> p.getType() == EntityTypes.SNOWBALL && p.getData() == a.entityId) != null
            && a.last(ClientboundEntityEventPacket.class, p -> true) != null && a.count(Items.SNOWBALL) == 2);
        check(b.health >= healthy, "It does not hurt");
        var bottle = PotionContents.createItemStack(Items.SPLASH_POTION, Potions.STRONG_HEALING).get(DataComponents.POTION_CONTENTS);
        a.take("splash_potion[potion_contents=strong_healing]", Items.SPLASH_POTION);
        a.command("tp Target Checker");
        b.expect("B stands next to A", () -> b.pos.distanceTo(a.pos) < 0.1);
        a.command("effect give Target instant_health 1 4");
        b.expect("B healthy", () -> b.health == 20);
        a.command("effect give Target instant_damage 1 1");
        b.expect("B injured", () -> b.health == 8);
        float weak = b.health;
        a.look(0, 90);
        a.log.clear();
        a.useItem();
        a.expect("Potion shatters in the color the client calculates", () -> a.last(ClientboundLevelEventPacket.class, p -> p.getType() == 2007 && p.getData() == bottle.getColor()) != null);
        b.expect("And heals B from " + weak, () -> b.health >= Math.min(20, weak + 7));
        a.take("splash_potion[potion_contents=long_fire_resistance]", Items.SPLASH_POTION);
        a.log.clear();
        a.useItem();
        a.expect("Fire resistance depends on distance", () -> a.effect(MobEffects.FIRE_RESISTANCE) != null && a.effect(MobEffects.FIRE_RESISTANCE).getEffectDurationTicks() > 7000);
        OUT.println("  Duration: " + a.effect(MobEffects.FIRE_RESISTANCE).getEffectDurationTicks() + " of 9600 ticks");
        a.log.clear();
        a.command("setblock ~ ~ ~ lava");
        Thread.sleep(700);
        check(a.health == 20 && !a.got(ClientboundDamageEventPacket.class) && a.shown(a.entityId, 0) instanceof Byte flags && (flags & 1) != 0, "Lava ignites but does no damage");
        a.command("setblock ~ ~ ~ water");
        a.expect("Water extinguishes", () -> a.shown(a.entityId, 0) instanceof Byte flags && (flags & 1) == 0);
        a.command("setblock ~ ~ ~ air");
        a.command("effect clear");
        a.command("effect clear Target");
        Thread.sleep(200);
        a.command("tp Target ~8 ~ ~");
        a.take("experience_bottle", Items.EXPERIENCE_BOTTLE);
        a.look(0, 90);
        a.log.clear();
        a.useItem();
        a.expect("Experience from the bottle", () -> a.last(ClientboundSetExperiencePacket.class, p -> p.getTotalExperience() >= 3 && p.getTotalExperience() <= 11) != null);
        a.command("effect give @s water_breathing 5");
        a.command("effect give @s instant_health 1 4");
        a.take("ender_pearl 2", Items.ENDER_PEARL);
        a.await(() -> a.health == 20, 2000);
        a.look(0, -20);
        a.log.clear();
        a.useItem();
        a.useItem();
        a.expect("Pearl thrown, the second one is on cooldown", () -> a.last(ClientboundCooldownPacket.class, p -> p.duration() == 20 && p.cooldownGroup().getPath().equals("ender_pearl")) != null);
        a.expect("Teleported to the point of impact", () -> a.pos.z > home.z + 10 && Math.abs(a.pos.y - y) < 0.3);
        a.expect("That costs five health points", () -> a.health >= 15 && a.health < 17 && a.last(ClientboundDamageEventPacket.class, p -> p.sourceType().is(net.minecraft.world.damagesource.DamageTypes.ENDER_PEARL)) != null);
        OUT.println("  Health: " + a.health);
        check(a.count(Items.ENDER_PEARL) == 1, "Only one pearl used, landing at " + a.pos);

        OUT.println("Death by an arrow");
        a.command("tp " + home.x + " " + home.y + " " + home.z);
        a.command("tp Target " + home.x + " " + home.y + " " + (home.z + 6));
        a.command("effect give Target speed infinite 2");
        a.command("effect give Target instant_damage 1 1");
        b.expect("Target weakened", () -> b.health > 0 && b.health <= 10);
        a.take("bow", Items.BOW);
        a.command("enchant @s power 5");
        a.command("enchant @s flame 1");
        a.command("give @s arrow 5");
        a.expect("Bow enchanted", () -> a.inventory[36].isEnchanted() && a.count(Items.ARROW) == 5);
        a.look(0, 0);
        b.log.clear();
        a.useItem();
        Thread.sleep(1200);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        b.expect("Power V kills with one shot", () -> b.got(ClientboundPlayerCombatKillPacket.class));
        String message = b.last(ClientboundPlayerCombatKillPacket.class, p -> true).message().getString();
        check(message.equals("Target was shot by Checker"), "Death message: " + message);
        b.log.clear();
        b.send(new ServerboundClientCommandPacket(ServerboundClientCommandPacket.Action.PERFORM_RESPAWN));
        b.expect("No effects after death", () -> b.got(ClientboundRespawnPacket.class) && b.health == 20 && !b.got(ClientboundUpdateMobEffectPacket.class));
        summary(a, b);
    }

    static void summary(Client... clients) {
        var all = new TreeMap<String, Integer>();
        for (var client : clients) client.seen.forEach((k, v) -> all.merge(k.replace("Clientbound", "").replace("Packet", ""), v, Integer::sum));
        OUT.println("Decoded packets: " + all);
    }

    /** Travels through natural terrain and decodes as many chunks as possible along the way. */
    static void tour(String host, int port, int wanted) throws Exception {
        OUT.println("Round trip");
        var a = join(host, port, "Traveler", 8);
        enter(a);
        a.command("gamemode spectator");
        a.expect("Spectator mode", () -> a.mode == GameType.SPECTATOR);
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
        check(done.size() >= wanted, done.size() + " chunks in " + String.format("%.1f", seconds) + " s checked, " + a.bytesInChunks / Math.max(1, done.size()) + " bytes per chunk");
        OUT.println("  " + kinds.size() + " Block types: " + kinds);
        OUT.println("  " + biomes.size() + " Biomes: " + biomes);
        summary(a);
    }

    /** Every kind of creature, trading, a raid and the bosses. The player needs operator rights, the world should be flat. */
    /** Value the open window shows, such as a price. */
    static int reading(Client a, int index) {
        var p = a.last(ClientboundContainerSetDataPacket.class, x -> x.getContainerId() == a.windowId && x.getId() == index);
        return p == null ? Integer.MIN_VALUE : p.getValue();
    }

    /** Puts a block down, opens it and lays items from the bar into its cells. */
    static void bench(Client a, BlockPos at, String block, MenuType<?> menu, String... items) throws Exception {
        if (a.menu != null) a.send(new ServerboundContainerClosePacket(a.windowId));
        a.menu = null;
        a.command("clear");
        a.command("setblock " + at.getX() + " " + at.getY() + " " + at.getZ() + " air");
        a.command("setblock " + at.getX() + " " + at.getY() + " " + at.getZ() + " " + block);
        a.await(() -> a.count(Items.DIAMOND_BLOCK) == 0 && a.inventory[36].isEmpty(), 1000);
        for (int i = 0; i < items.length; i++) {
            int slot = 36 + i;
            a.command("give @s " + items[i]);
            if (!a.await(() -> !a.inventory[slot].isEmpty(), 2000)) problem("Not received: " + items[i]);
        }
        a.hold(8);
        a.use(at, Direction.UP);
        a.expect(block + " opens", () -> a.menu == menu && !a.window.isEmpty());
        int bar = a.window.size() - 9;
        for (int i = 0; i < items.length; i++) {
            a.click(bar + i, 0, ContainerInput.QUICK_MOVE, Map.of());
            Thread.sleep(80);
        }
        Thread.sleep(150);
    }

    static ItemStack made(Client a, int slot) throws Exception {
        a.await(() -> !a.window.get(slot).isEmpty(), 1500);
        var made = a.window.get(slot).copy();
        a.click(slot, 0, ContainerInput.PICKUP, Map.of());
        a.await(() -> ItemStack.isSameItemSameComponents(a.cursor, made), 1500);
        return a.cursor;
    }

    static void press(Client a, int button) throws Exception {
        a.send(new ServerboundContainerButtonClickPacket(a.windowId, button));
        Thread.sleep(150);
    }

    static void benches(String host, int port) throws Exception {
        OUT.println("Workplaces");
        var a = join(host, port, "Keeper", 6);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("time set 3000");
        a.command("gamemode survival");
        a.expect("Survival mode", () -> a.mode == GameType.SURVIVAL);
        var at = BlockPos.containing(a.pos);
        var spot = at.offset(2, 0, 0);

        var recipes = a.last(ClientboundUpdateRecipesPacket.class, p -> true);
        check(recipes != null && recipes.itemSets().size() >= 8, "Recipe properties for all windows");
        if (recipes != null) {
            var granite = recipes.stonecutterRecipes().selectByInput(stack(Items.STONE, 1));
            check(granite.size() > 3, granite.size() + " stonecutter recipes for stone");
        }

        var jobs = List.of("blast_furnace", "smoker", "cartography_table", "brewing_stand", "composter", "barrel", "fletching_table",
            "water_cauldron[level=2]", "lectern", "stonecutter", "loom", "smithing_table", "grindstone");
        for (int i = 0; i < jobs.size(); i++) {
            a.command("setblock " + (at.getX() - 6 + i) + " " + at.getY() + " " + (at.getZ() + 5) + " " + jobs.get(i));
            a.command("summon villager ~" + (i - 6) + " ~ ~3");
        }
        var found = new TreeSet<String>();
        a.await(() -> {
            found.clear();
            for (var e : a.entities.values()) {
                if (e.getType() != EntityTypes.VILLAGER) continue;
                var p = a.last(ClientboundSetEntityDataPacket.class, x -> x.id() == e.getId() && x.packedItems().stream().anyMatch(v -> v.value() instanceof net.minecraft.world.entity.npc.villager.VillagerData));
                if (p == null) continue;
                for (var v : p.packedItems()) if (v.value() instanceof net.minecraft.world.entity.npc.villager.VillagerData d) found.add(d.profession().unwrapKey().orElseThrow().identifier().getPath());
            }
            found.remove("none");
            return found.size() == 13;
        }, 25000);
        check(found.size() == 13, found.size() + " professions: " + found);
        a.command("kill @e[type=villager]");
        for (int i = 0; i < jobs.size(); i++) a.command("setblock " + (at.getX() - 6 + i) + " " + at.getY() + " " + (at.getZ() + 5) + " air");

        bench(a, spot, "stonecutter", MenuType.STONECUTTER, "stone 3");
        press(a, 0);
        check(!made(a, 1).isEmpty() && a.window.get(0).getCount() == 2, "Cut: " + a.cursor);

        bench(a, spot, "smithing_table", MenuType.SMITHING, "netherite_upgrade_smithing_template", "diamond_sword", "netherite_ingot");
        check(made(a, 3).is(Items.NETHERITE_SWORD), "Forged: " + a.cursor);
        bench(a, spot, "smithing_table", MenuType.SMITHING, "bolt_armor_trim_smithing_template", "iron_chestplate", "amethyst_shard");
        check(made(a, 3).has(DataComponents.TRIM), "Trimmed: " + a.cursor.get(DataComponents.TRIM));

        bench(a, spot, "loom", MenuType.LOOM, "white_banner", "red_dye");
        press(a, 3);
        check(made(a, 3).getOrDefault(DataComponents.BANNER_PATTERNS, net.minecraft.world.level.block.entity.BannerPatternLayers.EMPTY).layers().size() == 1, "Woven: " + a.cursor.get(DataComponents.BANNER_PATTERNS));

        bench(a, spot, "cartography_table", MenuType.CARTOGRAPHY_TABLE, "paper 5");
        check(a.window.get(1).getCount() == 5, "Paper lies in the second cell");
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.expect("Closing gives the paper back", () -> a.count(Items.PAPER) == 5);

        a.command("xp set @s 40 levels");
        bench(a, spot, "anvil", MenuType.ANVIL, "diamond_sword");
        a.send(new ServerboundRenameItemPacket("Excalibur"));
        a.await(() -> reading(a, 0) == 1, 2000);
        check(reading(a, 0) == 1 && made(a, 2).getHoverName().getString().equals("Excalibur"), "Renamed for one level: " + a.cursor.getHoverName().getString());
        a.expect("The level is gone", () -> { var p = a.last(ClientboundSetExperiencePacket.class, x -> true); return p != null && p.getExperienceLevel() == 39; });

        for (int x = -2; x <= 2; x++) for (int z = -2; z <= 2; z++) {
            if ((Math.abs(x) == 2 || Math.abs(z) == 2) && !(x == -2 && z == 0)) a.command("setblock " + (spot.getX() + x) + " " + (spot.getY() + 1) + " " + (spot.getZ() + z) + " bookshelf");
        }
        bench(a, spot, "enchanting_table", MenuType.ENCHANTMENT, "diamond_pickaxe", "lapis_lazuli 5");
        a.await(() -> reading(a, 2) > 0, 2000);
        check(reading(a, 2) == 30 && reading(a, 6) >= 0 && reading(a, 9) > 0, "Offers for " + reading(a, 0) + ", " + reading(a, 1) + " and " + reading(a, 2) + " levels");
        press(a, 2);
        a.expect("Enchanted for three lapis lazuli", () -> a.window.get(0).isEnchanted() && a.window.get(1).getCount() == 2);
        OUT.println("  " + a.window.get(0).getEnchantments());
        var enchanted = made(a, 0).copy();
        a.command("fill " + (spot.getX() - 2) + " " + (spot.getY() + 1) + " " + (spot.getZ() - 2) + " " + (spot.getX() + 2) + " " + (spot.getY() + 1) + " " + (spot.getZ() + 2) + " air");
        a.click(0, 0, ContainerInput.PICKUP, Map.of());

        bench(a, spot, "grindstone", MenuType.GRINDSTONE, "stick");
        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.menu = null;
        a.take("diamond_sword", Items.DIAMOND_SWORD);
        a.command("enchant @s sharpness 3");
        a.await(() -> a.inventory[36].isEnchanted(), 2000);
        a.use(spot, Direction.UP);
        a.await(() -> a.menu == MenuType.GRINDSTONE && !a.window.isEmpty(), 2000);
        a.click(a.window.size() - 9, 0, ContainerInput.QUICK_MOVE, Map.of());
        check(!made(a, 2).isEnchanted() && a.cursor.is(Items.DIAMOND_SWORD), "Ground: " + a.cursor);

        bench(a, spot, "brewing_stand", MenuType.BREWING_STAND, "potion[potion_contents=water]", "nether_wart", "blaze_powder");
        a.expect("The stand brews", () -> reading(a, 0) > 0 && reading(a, 1) > 0);
        a.await(() -> a.window.get(3).isEmpty(), 25000);
        var potion = a.window.get(0).get(DataComponents.POTION_CONTENTS);
        check(potion != null && potion.is(net.minecraft.world.item.alchemy.Potions.AWKWARD), "Brewed: " + potion);

        a.command("fill " + (spot.getX() - 1) + " " + (spot.getY() - 1) + " " + (spot.getZ() - 1) + " " + (spot.getX() + 1) + " " + (spot.getY() - 1) + " " + (spot.getZ() + 1) + " iron_block");
        bench(a, spot, "beacon", MenuType.BEACON, "emerald");
        a.expect("The beacon stands on one layer", () -> reading(a, 0) == 1);
        a.send(new ServerboundSetBeaconPacket(Optional.of(net.minecraft.world.effect.MobEffects.SPEED), Optional.empty()));
        a.expect("The payment is used up", () -> a.window.get(0).isEmpty());
        a.await(() -> a.effect(net.minecraft.world.effect.MobEffects.SPEED) != null, 6000);
        check(a.effect(net.minecraft.world.effect.MobEffects.SPEED) != null, "The beacon gives speed");

        a.send(new ServerboundContainerClosePacket(a.windowId));
        a.menu = null;
        a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " air");
        a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " lectern");
        a.take("writable_book", Items.WRITABLE_BOOK);
        a.send(new ServerboundEditBookPacket(0, List.of("One", "Two", "Three"), Optional.of("Notes")));
        a.command("give @s stick");
        a.await(() -> a.count(Items.STICK) == 1, 2000);
        a.useItem();
        a.expect("The signed book opens", () -> a.got(ClientboundOpenBookPacket.class));
        a.use(spot, Direction.UP);
        a.await(() -> a.block(spot).getValue(net.minecraft.world.level.block.LecternBlock.HAS_BOOK), 2000);
        a.use(spot, Direction.UP);
        a.expect("The lectern shows the book", () -> a.menu == MenuType.LECTERN && a.window.size() == 1 && a.window.get(0).has(DataComponents.WRITTEN_BOOK_CONTENT));
        press(a, 2);
        a.expect("Next page", () -> reading(a, 0) == 1);
        press(a, 3);
        a.expect("The book is back", () -> a.count(Items.WRITTEN_BOOK) == 1);
        for (var s : a.inventory) if (s.is(Items.WRITTEN_BOOK)) OUT.println("  " + s.get(DataComponents.WRITTEN_BOOK_CONTENT));

        a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " cauldron");
        a.take("water_bucket", Items.WATER_BUCKET);
        a.use(spot, Direction.UP);
        a.expect("The cauldron is full, the bucket empty", () -> a.is(spot, Blocks.WATER_CAULDRON) && a.count(Items.BUCKET) == 1);
        a.take("glass_bottle", Items.GLASS_BOTTLE);
        a.use(spot, Direction.UP);
        a.expect("A bottle of water", () -> a.count(Items.POTION) == 1);
        summary(a);
    }

    /** The world as this client sees it, for asking the rules of the game. In daylight. */
    static net.minecraft.world.level.LevelReader eyes(Client a) {
        InvocationHandler answer = (proxy, method, args) -> switch (method.getName()) {
            case "getBlockState" -> a.block((BlockPos) args[0]);
            case "getFluidState" -> a.block((BlockPos) args[0]).getFluidState();
            case "getBlockEntity" -> null;
            case "getMinY" -> -64;
            case "getHeight" -> 384;
            case "getRawBrightness", "getMaxLocalRawBrightness", "getBrightness" -> 15;
            case "canSeeSky" -> true;
            case "isClientSide" -> false;
            default -> {
                if (method.isDefault()) yield InvocationHandler.invokeDefault(proxy, method, args);
                throw new UnsupportedOperationException(method.toString());
            }
        };
        var kind = net.minecraft.world.level.LevelReader.class;
        return (net.minecraft.world.level.LevelReader) Proxy.newProxyInstance(kind.getClassLoader(), new Class<?>[] {kind}, answer);
    }

    /** Clicks this side like someone who looks at the block, and waits for the answer of the server. */
    static void put(Client a, BlockPos at, Direction face) throws Exception {
        var to = Vec3.atCenterOf(at).subtract(a.pos.add(0, 1.62, 0));
        a.look((float) Math.toDegrees(Math.atan2(-to.x, to.z)), (float) Math.toDegrees(-Math.atan2(to.y, Math.hypot(to.x, to.z))));
        int sequence = a.use(at, face);
        if (!a.await(() -> a.last(ClientboundBlockChangedAckPacket.class, p -> p.sequence() >= sequence) != null, 2000)) problem("No answer to a click");
        Thread.sleep(5);
    }

    static void block(Client a, BlockPos at, String name) throws Exception {
        a.command("setblock " + at.getX() + " " + at.getY() + " " + at.getZ() + " " + name);
        var block = BuiltInRegistries.BLOCK.getValue(net.minecraft.resources.Identifier.withDefaultNamespace(name));
        if (!a.await(() -> a.is(at, block), 2000)) problem("Block does not appear: " + name);
    }

    /** What needs support only stands where the game itself allows it. Needs a flat world. */
    static void holders(String host, int port) throws Exception {
        OUT.println("Holders");
        var a = join(host, port, "Keeper", 4);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("time set 6000");
        a.command("gamemode creative");
        a.expect("Creative mode", () -> a.mode == GameType.CREATIVE);
        var eyes = eyes(a);
        var spot = BlockPos.containing(a.pos).offset(2, 2, 1);
        var cocoa = Blocks.COCOA.defaultBlockState();
        var facing = net.minecraft.world.level.block.CocoaBlock.FACING;
        check(Blocks.JUNGLE_LOG.defaultBlockState().is(net.minecraft.tags.BlockTags.SUPPORTS_COCOA), "The client knows what holds cocoa");

        // Cocoa on every side of all sorts of blocks
        int right = 0, all = 0;
        var wrong = new TreeSet<String>();
        a.give(36, stack(Items.COCOA_BEANS, 64));
        a.hold(0);
        for (var name : List.of("grass_block", "dirt", "stone", "oak_log", "jungle_planks", "jungle_leaves", "glass", "jungle_log", "stripped_jungle_log", "jungle_wood", "stripped_jungle_wood")) {
            block(a, spot, name);
            boolean holds = a.block(spot).is(net.minecraft.tags.BlockTags.SUPPORTS_COCOA);
            for (var face : Direction.values()) {
                var at = spot.relative(face);
                put(a, spot, face);
                var expected = holds && face.getAxis().isHorizontal() ? cocoa.setValue(facing, face.getOpposite()) : Blocks.AIR.defaultBlockState();
                all++;
                if (a.block(at) == expected) right++; else wrong.add(name + " " + face + ": " + a.block(at));
                if (!a.block(at).isAir()) block(a, at, "air");
            }
        }
        check(right == all, right + " of " + all + " sides treat cocoa like the game " + wrong);
        block(a, spot, "jungle_log");
        put(a, spot, Direction.WEST);
        check(a.is(spot.west(), Blocks.COCOA), "Cocoa hangs on the log");
        block(a, spot, "oak_log");
        a.expect("Without jungle wood it falls", () -> a.block(spot.west()).isAir());

        // Everything else that cannot float
        int tried = 0, stood = 0;
        var floating = new TreeSet<String>();
        block(a, spot, "air");
        for (var item : BuiltInRegistries.ITEM) {
            if (!(item instanceof BlockItem kind)) continue;
            boolean picky = kind.getBlock().getStateDefinition().getPossibleStates().stream().anyMatch(state -> !state.canSurvive(eyes, spot.above(8)));
            if (!picky) continue;
            tried++;
            var name = BuiltInRegistries.ITEM.getKey(item).getPath();
            a.give(36, stack(item, 1));
            for (var face : List.of(Direction.UP, Direction.WEST, Direction.DOWN)) {
                block(a, spot, "stone");
                var at = spot.relative(face);
                put(a, spot, face);
                var state = a.block(at);
                if (state.isAir()) continue;
                stood++;
                if (!state.canSurvive(eyes, at)) floating.add(name + " " + face + " " + state);
                block(a, spot, "air");
                if (!a.await(() -> a.block(at).isAir() || a.block(at).canSurvive(eyes, at), 1500)) floating.add(name + " " + face + " stays without its holder");
                if (!a.block(at).isAir()) a.command("fill " + (spot.getX() - 1) + " " + (spot.getY() - 1) + " " + (spot.getZ() - 1) + " " + (spot.getX() + 1) + " " + (spot.getY() + 2) + " " + (spot.getZ() + 1) + " air");
                a.await(() -> a.block(at).isAir(), 1000);
            }
        }
        check(floating.isEmpty(), tried + " kinds that need support, " + stood + " placements, floating: " + floating);
        summary(a);
    }

    /** Everything a client knows about a map, put together from the parts it received. */
    static byte[] picture(Client a, int id) {
        var colors = new byte[128 * 128];
        synchronized (a.log) {
            for (var p : a.log) if (p instanceof ClientboundMapItemDataPacket m && m.mapId().id() == id && m.colorPatch().isPresent()) {
                var patch = m.colorPatch().get();
                for (int x = 0; x < patch.width(); x++) for (int y = 0; y < patch.height(); y++) {
                    colors[patch.startX() + x + (patch.startY() + y) * 128] = patch.mapColors()[x + y * patch.width()];
                }
            }
        }
        return colors;
    }

    static Set<String> marks(Client a, int id) {
        var p = a.last(ClientboundMapItemDataPacket.class, m -> m.mapId().id() == id && m.decorations().isPresent());
        var names = new TreeSet<String>();
        if (p != null) for (var d : p.decorations().get()) names.add(d.type().unwrapKey().orElseThrow().identifier().getPath());
        return names;
    }

    static int map(ItemStack item) {
        var id = item.get(DataComponents.MAP_ID);
        return id == null ? -1 : id.id();
    }

    static long drawn(Client a, int id) {
        int count = 0;
        for (var c : picture(a, id)) if (c != 0) count++;
        return count;
    }

    /** Needs a world with terrain. */
    static void maps(String host, int port) throws Exception {
        OUT.println("Maps");
        var a = join(host, port, "Keeper", 8);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("time set 3000");
        a.command("gamemode survival");
        a.expect("Survival mode", () -> a.mode == GameType.SURVIVAL);
        var at = BlockPos.containing(a.pos);
        a.command("clear");
        a.command("give @s map");
        a.await(() -> !a.inventory[36].isEmpty(), 2000);
        a.hold(0);
        a.useItem();
        a.expect("The empty map becomes a real one", () -> map(a.inventory[36]) >= 0);
        int id = map(a.inventory[36]);
        a.await(() -> false, 2500);
        check(drawn(a, id) > 3000, drawn(a, id) + " pixels drawn, markers " + marks(a, id));
        check(marks(a, id).contains("player"), "The player is on their map");

        // Every pixel close by shows the color the game itself has for the topmost block.
        var colors = picture(a, id);
        int cx = Math.floorDiv(at.getX() + 64, 128) * 128, cz = Math.floorDiv(at.getZ() + 64, 128) * 128;
        int right = 0, all = 0;
        var wrong = new TreeMap<String, Integer>();
        for (int x = at.getX() - 30; x <= at.getX() + 30; x++) for (int z = at.getZ() - 30; z <= at.getZ() + 30; z++) {
            int px = x - cx + 64, pz = z - cz + 64;
            if (px < 0 || pz < 0 || px > 127 || pz > 127) continue;
            int y = 319;
            var none = net.minecraft.world.level.material.MapColor.NONE;
            while (y > -64 && a.block(new BlockPos(x, y, z)).getMapColor(net.minecraft.world.level.EmptyBlockGetter.INSTANCE, BlockPos.ZERO) == none) y--;
            var state = a.block(new BlockPos(x, y, z));
            var expected = state.getMapColor(net.minecraft.world.level.EmptyBlockGetter.INSTANCE, BlockPos.ZERO);
            if (!state.getFluidState().isEmpty()) expected = state.getFluidState().createLegacyBlock().getMapColor(net.minecraft.world.level.EmptyBlockGetter.INSTANCE, BlockPos.ZERO);
            all++;
            if ((colors[px + pz * 128] & 255) >> 2 == expected.id) right++; else wrong.merge(state + " is " + ((colors[px + pz * 128] & 255) >> 2), 1, Integer::sum);
        }
        check(all > 500 && right == all, right + " of " + all + " pixels have the color of the game " + wrong);

        a.command("setblock " + (at.getX() + 1) + " " + at.getY() + " " + at.getZ() + " red_banner");
        a.await(() -> false, 300);
        a.use(at.offset(1, 0, 0), Direction.UP);
        a.expect("A banner is noted on the map", () -> marks(a, id).contains("banner_red"));
        a.command("setblock " + (at.getX() + 1) + " " + at.getY() + " " + at.getZ() + " air");
        a.expect("Without the banner, the marker disappears", () -> !marks(a, id).contains("banner_red"));

        var spot = at.offset(2, 0, 0);
        var ways = List.of("paper", "glass_pane", "map");
        for (var way : ways) {
            a.command("clear");
            a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " air");
            a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " cartography_table");
            a.await(() -> a.inventory[36].isEmpty(), 1000);
            a.command("give @s map");
            a.await(() -> !a.inventory[36].isEmpty(), 2000);
            a.hold(0);
            a.useItem();
            a.await(() -> map(a.inventory[36]) >= 0, 2000);
            int old = map(a.inventory[36]);
            a.await(() -> false, 1000);
            a.command("give @s " + way);
            a.await(() -> !a.inventory[37].isEmpty(), 2000);
            a.hold(8);
            a.menu = null;
            a.use(spot, Direction.UP);
            a.expect("The cartography table opens", () -> a.menu == MenuType.CARTOGRAPHY_TABLE && !a.window.isEmpty());
            int bar = a.window.size() - 9;
            for (int i = 0; i < 2; i++) { a.click(bar + i, 0, ContainerInput.QUICK_MOVE, Map.of()); Thread.sleep(120); }
            a.await(() -> !a.window.get(2).isEmpty(), 2000);
            a.click(2, 0, ContainerInput.QUICK_MOVE, Map.of());
            a.await(() -> a.window.get(0).isEmpty() && a.window.get(1).isEmpty(), 2000);
            a.await(() -> false, 200);
            ItemStack made = ItemStack.EMPTY;
            int slot = 0;
            for (int i = 3; i < a.window.size(); i++) if (map(a.window.get(i)) >= 0) { made = a.window.get(i); slot = i; }
            a.send(new ServerboundContainerClosePacket(a.windowId));
            a.menu = null;
            a.hold(slot - bar);
            int now = map(made);
            a.await(() -> a.last(ClientboundMapItemDataPacket.class, m -> m.mapId().id() == now) != null, 3000);
            a.await(() -> false, 300);
            var sent = a.last(ClientboundMapItemDataPacket.class, m -> m.mapId().id() == now);
            boolean fits = sent != null && !made.has(DataComponents.MAP_POST_PROCESSING) && switch (way) {
                case "paper" -> now != old && sent.scale() == 1 && !sent.locked();
                case "glass_pane" -> now != old && sent.locked() && Arrays.equals(picture(a, now), picture(a, old));
                default -> now == old && made.getCount() == 2;
            };
            check(fits, "Cartography table with " + way + ": " + made + " " + old + " -> " + now);
        }
        a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " air");

        // A framed map also reaches someone who never held it.
        a.command("clear");
        a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " stone");
        a.take("item_frame", Items.ITEM_FRAME);
        a.use(spot, Direction.WEST);
        a.expect("The frame hangs", () -> a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.ITEM_FRAME));
        a.command("clear");
        a.await(() -> a.inventory[36].isEmpty(), 1000);
        a.command("give @s map");
        a.await(() -> !a.inventory[36].isEmpty(), 2000);
        a.hold(0);
        a.useItem();
        a.await(() -> map(a.inventory[36]) >= 0, 2000);
        int framed = map(a.inventory[36]);
        a.await(() -> false, 1000);
        a.entities.values().stream().filter(e -> e.getType() == EntityTypes.ITEM_FRAME).findFirst().ifPresent(e ->
            a.send(new ServerboundInteractPacket(e.getId(), InteractionHand.MAIN_HAND, new Vec3(0, 0, 0), false)));
        a.expect("The map hangs in the frame", () -> a.inventory[36].isEmpty() && marks(a, framed).contains("frame"));
        var b = join(host, port, "Guest", 8);
        enter(b);
        b.expect("Someone else sees the same picture", () -> Arrays.equals(picture(b, framed), picture(a, framed)) && marks(b, framed).equals(Set.of("frame")));

        // Loot shows its destination in the hand, a cartographer only sells finished maps.
        a.command("clear");
        a.command("give @s buried_treasure_map");
        a.await(() -> !a.inventory[36].isEmpty(), 2000);
        if (!a.await(() -> map(a.inventory[36]) >= 0, 20000)) problem("The treasure map stays blank");
        var goals = a.inventory[36].get(DataComponents.MAP_DECORATIONS);
        int treasure = map(a.inventory[36]);
        a.await(() -> false, 400);
        check(goals != null && goals.decorations().size() == 1 && marks(a, treasure).contains("red_x") && drawn(a, treasure) > 0, "Treasure map: " + goals + " " + marks(a, treasure) + ", " + drawn(a, treasure) + " pixels");

        a.command("setblock " + spot.getX() + " " + spot.getY() + " " + spot.getZ() + " cartography_table");
        a.command("summon villager ~1 ~ ~1");
        a.command("give @s paper 64");
        a.command("give @s paper 64");
        a.command("give @s paper 64");
        a.command("give @s compass 2");
        a.command("give @s emerald 64");
        a.await(() -> false, 4000);
        Runnable talk = () -> a.entities.values().stream().filter(e -> e.getType() == EntityTypes.VILLAGER).findFirst().ifPresent(e ->
            a.send(new ServerboundInteractPacket(e.getId(), InteractionHand.MAIN_HAND, new Vec3(0, 1, 0), false)));
        for (int round = 0; round < 3; round++) {
            a.menu = null;
            talk.run();
            a.await(() -> a.menu == MenuType.MERCHANT, 2000);
            var list = a.last(ClientboundMerchantOffersPacket.class, p -> true);
            int paper = 0;
            for (int i = 0; list != null && i < list.getOffers().size(); i++) if (list.getOffers().get(i).getCostA().is(Items.PAPER)) paper = i;
            for (int i = 0; i < 3; i++) {
                a.send(new ServerboundSelectTradePacket(paper));
                a.await(() -> !a.window.get(2).isEmpty(), 600);
                a.click(2, 0, ContainerInput.QUICK_MOVE, Map.of());
                Thread.sleep(150);
            }
            a.send(new ServerboundContainerClosePacket(a.windowId));
            a.await(() -> false, 2500);
        }
        a.await(() -> false, 6000);
        a.menu = null;
        talk.run();
        a.await(() -> a.menu == MenuType.MERCHANT, 2000);
        var goods = a.last(ClientboundMerchantOffersPacket.class, p -> true);
        check(goods != null && goods.getVillagerLevel() >= 2, "The cartographer has reached level " + (goods == null ? 0 : goods.getVillagerLevel()));
        if (goods != null) {
            boolean ready = true;
            int pick = -1;
            for (int i = 0; i < goods.getOffers().size(); i++) {
                var offer = goods.getOffers().get(i);
                OUT.println("  " + offer.getCostA() + " + " + offer.getCostB() + " -> " + offer.getResult() + (offer.isOutOfStock() ? " (sold out)" : ""));
                boolean chart = offer.getResult().getItem().toString().endsWith("_map") && !offer.getResult().is(Items.MAP);
                ready &= !chart || map(offer.getResult()) >= 0;
                if (chart) pick = i;
            }
            check(ready, "Every explorer map on offer knows its destination");
            if (pick >= 0) {
                int wanted = map(goods.getOffers().get(pick).getResult());
                a.send(new ServerboundSelectTradePacket(pick));
                a.await(() -> !a.window.get(2).isEmpty(), 1500);
                OUT.println("  In the cells: " + a.window.subList(0, 3) + ", inventory " + a.window.stream().skip(3).filter(s -> !s.isEmpty()).toList());
                a.click(2, 0, ContainerInput.QUICK_MOVE, Map.of());
                a.expect("The explorer map changes hands", () -> a.window.stream().skip(3).anyMatch(s -> map(s) == wanted));
            }
        }
        summary(a, b);
    }

    static void zoo(String host, int port) throws Exception {
        OUT.println("Zoo");
        var a = join(host, port, "Keeper", 6);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("gamemode creative");
        a.expect("Creative mode", () -> a.mode == GameType.CREATIVE);
        var kinds = new TreeSet<String>();
        int number = 0;
        for (var key : BuiltInRegistries.ENTITY_TYPE.keySet()) {
            var type = BuiltInRegistries.ENTITY_TYPE.getValue(key);
            if (type == EntityTypes.PLAYER) continue;
            a.command("summon " + key.getPath() + " ~" + (number % 5 * 3 - 6) + " ~ ~6");
            if (a.await(() -> a.entities.values().stream().anyMatch(e -> e.getType() == type), 250)) kinds.add(key.getPath());
            if (++number % 20 == 0) a.command("kill @e");
        }
        a.await(() -> false, 1000);
        a.command("kill @e");
        check(kinds.size() > 90, kinds.size() + " kinds: " + kinds);

        var at = BlockPos.containing(a.pos);
        a.command("setblock " + (at.getX() + 3) + " " + at.getY() + " " + at.getZ() + " lectern");
        a.command("summon villager ~2 ~ ~");
        a.await(() -> a.last(ClientboundEntityEventPacket.class, p -> true) != null, 500);
        a.await(() -> false, 8000);
        // It walks around and is sometimes out of reach.
        for (int i = 0; i < 30 && !a.got(ClientboundMerchantOffersPacket.class); i++) {
            a.entities.values().stream().filter(e -> e.getType() == EntityTypes.VILLAGER).forEach(e ->
                a.send(new ServerboundInteractPacket(e.getId(), InteractionHand.MAIN_HAND, new Vec3(0, 1, 0), false)));
            a.await(() -> a.got(ClientboundMerchantOffersPacket.class), 500);
        }
        a.expect("A villager offers its goods", () -> a.got(ClientboundMerchantOffersPacket.class));
        var goods = a.last(ClientboundMerchantOffersPacket.class, p -> true);
        check(goods != null && goods.getOffers().size() == 2 && a.menu == MenuType.MERCHANT, "Two offers for a beginner");
        if (goods != null) goods.getOffers().forEach(o -> OUT.println("  " + o.getCostA() + " + " + o.getCostB() + " -> " + o.getResult()));
        a.send(new ServerboundContainerClosePacket(a.windowId));

        a.command("event trader");
        a.expect("Llamas are on the leash", () -> a.last(ClientboundSetEntityLinkPacket.class, p -> p.getDestId() > 0) != null);
        a.command("event raid");
        a.expect("Bar of the raid", () -> a.got(ClientboundBossEventPacket.class));
        a.await(() -> a.last(ClientboundSetEquipmentPacket.class, p -> banner(p) != null) != null, 25000);
        var worn = a.last(ClientboundSetEquipmentPacket.class, p -> banner(p) != null);
        check(worn != null && banner(worn).get(DataComponents.BANNER_PATTERNS).layers().size() == 8, "The captain wears its banner");
        if (worn != null) check(ItemStack.isSameItemSameComponents(banner(worn), ominous(a)), "It equals the banner of the game");
        a.command("event stop");
        a.command("kill @e");
        summary(a);
    }

    /** Waits until bosses and evokers have shown everything they throw. */
    static void bosses(String host, int port) throws Exception {
        OUT.println("Bosses");
        var a = join(host, port, "Keeper", 6);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("effect give @s resistance 600 5");
        a.command("gamemode survival");
        a.command("summon evoker ~8 ~ ~");
        a.command("summon ender_dragon ~ ~20 ~20");
        var wanted = List.of("vex", "evoker_fangs", "dragon_fireball", "area_effect_cloud", "wither_skull");
        var seen = ConcurrentHashMap.newKeySet();
        for (int i = 0; i < 500 && seen.size() < wanted.size() && a.closed == null; i++) {
            if (i == 100) a.command("summon wither ~-10 ~ ~");
            a.await(() -> false, 100);
            synchronized (a.log) {
                for (var packet : a.log) {
                    if (packet instanceof ClientboundAddEntityPacket p) seen.add(BuiltInRegistries.ENTITY_TYPE.getKey(p.getType()).getPath());
                }
            }
            seen.retainAll(wanted);
        }
        check(seen.size() == wanted.size(), "Seen: " + seen);
        a.command("kill @e");
        summary(a);
    }

    static ItemStack banner(ClientboundSetEquipmentPacket packet) {
        return packet.getSlots().stream().filter(s -> s.getFirst() == EquipmentSlot.HEAD).map(s -> s.getSecond())
            .filter(s -> s.has(DataComponents.BANNER_PATTERNS)).findFirst().orElse(null);
    }

    static ItemStack ominous(Client a) {
        return net.minecraft.world.entity.raid.Raid.getOminousBannerInstance(a.registries.lookupOrThrow(Registries.BANNER_PATTERN));
    }

    /** Encrypted login against a mock of the login service on port `port + 1000`. */
    /** All crafting recipes of the installed game */
    static List<net.minecraft.world.item.crafting.CraftingRecipe> recipes(Client a) throws Exception {
        var out = new ArrayList<net.minecraft.world.item.crafting.CraftingRecipe>();
        var ops = a.registries.createSerializationContext(com.mojang.serialization.JsonOps.INSTANCE);
        var source = Path.of(ItemStack.class.getProtectionDomain().getCodeSource().getLocation().toURI());
        try (var jar = new java.util.zip.ZipFile(source.toFile())) {
            for (var entry : Collections.list(jar.entries())) {
                if (!entry.getName().startsWith("data/minecraft/recipe/") || !entry.getName().endsWith(".json")) continue;
                var json = com.google.gson.JsonParser.parseString(new String(jar.getInputStream(entry).readAllBytes(), java.nio.charset.StandardCharsets.UTF_8));
                // Enlarging maps needs a world, and there are no maps in these grids.
                if (!json.getAsJsonObject().get("type").getAsString().contains("crafting") || entry.getName().contains("map_extending")) continue;
                var recipe = net.minecraft.world.item.crafting.Recipe.DIRECT_CODEC.parse(ops, json).getOrThrow();
                if (recipe instanceof net.minecraft.world.item.crafting.CraftingRecipe crafting) out.add(crafting);
            }
        }
        return out;
    }

    /** Random grids of matching ingredients. The recipes of the game say what has to come out and what remains. */
    static void crafts(String host, int port) throws Exception {
        OUT.println("Special recipes");
        var a = join(host, port, "Keeper", 4);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("gamemode creative");
        a.expect("Creative mode", () -> a.mode == GameType.CREATIVE);
        var recipes = recipes(a);
        check(recipes.size() > 1000, recipes.size() + " recipes of the game");
        var random = new Random(263);
        var dyes = new ArrayList<ItemStack>();
        var boxes = new ArrayList<ItemStack>();
        for (var color : DyeColor.values()) {
            dyes.add(stack(BuiltInRegistries.ITEM.getValue(Identifier.withDefaultNamespace(color.getName() + "_dye")), 1));
            for (var kind : List.of("_shulker_box", "_bundle")) boxes.add(stack(BuiltInRegistries.ITEM.getValue(Identifier.withDefaultNamespace(color.getName() + kind)), 1));
        }
        var enchantments = a.registries.lookupOrThrow(Registries.ENCHANTMENT);
        var worn = new ArrayList<ItemStack>();
        for (var item : List.of(Items.IRON_PICKAXE, Items.ELYTRA, Items.SHIELD)) {
            for (int i = 0; i < 2; i++) {
                var tool = stack(item, 1);
                tool.setDamageValue(tool.getMaxDamage() * (i + 2) / 4);
                tool.enchant(enchantments.getOrThrow(i == 0 ? Enchantments.VANISHING_CURSE : Enchantments.UNBREAKING), i + 1);
                worn.add(tool);
            }
        }
        var leather = new ArrayList<ItemStack>();
        for (var item : List.of(Items.LEATHER_BOOTS, Items.LEATHER_HELMET, Items.LEATHER_HORSE_ARMOR, Items.WOLF_ARMOR)) {
            var tinted = stack(item, 1);
            tinted.set(DataComponents.DYED_COLOR, new net.minecraft.world.item.component.DyedItemColor(0x123456 + leather.size() * 0x10203));
            leather.addAll(List.of(stack(item, 1), tinted));
        }
        var patterns = a.registries.lookupOrThrow(Registries.BANNER_PATTERN);
        var flags = new ArrayList<ItemStack>();
        for (var color : List.of("red", "blue")) {
            var banner = BuiltInRegistries.ITEM.getValue(Identifier.withDefaultNamespace(color + "_banner"));
            for (int layers : new int[] {0, 0, 2, 6, 7}) {
                var flag = stack(banner, 1);
                var builder = new BannerPatternLayers.Builder();
                for (int i = 0; i < layers; i++) builder.add(patterns.listElements().skip(i * 3 + 1).findFirst().get(), DyeColor.byId(i));
                if (layers > 0) flag.set(DataComponents.BANNER_PATTERNS, builder.build());
                flags.add(flag);
            }
        }
        flags.addAll(List.of(stack(Items.SHIELD, 1), stack(Items.SHIELD, 1), stack(Items.SHIELD, 1)));
        var books = new ArrayList<>(List.of(stack(Items.WRITABLE_BOOK, 1), stack(Items.WRITABLE_BOOK, 1), stack(Items.WRITABLE_BOOK, 1)));
        for (int age = 0; age < 3; age++) {
            var book = stack(Items.WRITTEN_BOOK, 1);
            book.set(DataComponents.WRITTEN_BOOK_CONTENT, new net.minecraft.world.item.component.WrittenBookContent(
                net.minecraft.server.network.Filterable.passThrough("Diary"), "Keeper", age, List.of(net.minecraft.server.network.Filterable.passThrough(Component.literal("Page"))), true));
            books.add(book);
        }
        var star = stack(Items.FIREWORK_STAR, 1);
        star.set(DataComponents.FIREWORK_EXPLOSION, new net.minecraft.world.item.component.FireworkExplosion(net.minecraft.world.item.component.FireworkExplosion.Shape.BURST,
            it.unimi.dsi.fastutil.ints.IntList.of(0x123456, 0xABCDEF), it.unimi.dsi.fastutil.ints.IntList.of(0x777777), true, false));
        var powder = stack(Items.GUNPOWDER, 1);
        var sparks = new ArrayList<>(List.of(powder, powder, powder, powder, stack(Items.PAPER, 1), stack(Items.PAPER, 1), star, star));
        var shells = new ArrayList<>(List.of(powder, powder, powder, stack(Items.FEATHER, 1), stack(Items.CREEPER_HEAD, 1), stack(Items.FIRE_CHARGE, 1),
            stack(Items.GOLD_NUGGET, 1), stack(Items.DIAMOND, 1), stack(Items.GLOWSTONE_DUST, 1), star));
        var stews = new ArrayList<>(List.of(stack(Items.BOWL, 1), stack(Items.RED_MUSHROOM, 1), stack(Items.BROWN_MUSHROOM, 1), stack(Items.WITHER_ROSE, 1)));
        boxes.addAll(List.of(stack(Items.SHULKER_BOX, 1), stack(Items.BUNDLE, 1)));
        var pools = List.of(worn, leather, flags, books, sparks, shells, stews, boxes);

        int right = 0, made = 0, all = 0;
        var kinds = new TreeMap<String, Integer>();
        var wrong = new ArrayList<String>();
        long end = System.nanoTime() + 48_000_000_000L;
        while (System.nanoTime() < end && all < 160 && a.closed == null) {
            var pool = pools.get(all % pools.size());
            boolean dyed = pool == leather || pool == shells || pool == boxes;
            var grid = new ArrayList<ItemStack>();
            ItemStack expected = ItemStack.EMPTY;
            List<ItemStack> rest = List.of();
            // Most grids should result in something, so a few attempts are made.
            for (int attempt = 0; attempt < 12 && expected.isEmpty(); attempt++) {
                grid.clear();
                int filled = 2 + random.nextInt(3);
                if (pool == stews) grid.addAll(stews);
                while (pool != stews && grid.size() < filled) {
                    var from = dyed && !grid.isEmpty() && random.nextInt(3) > 0 ? dyes : pool;
                    grid.add(from.get(random.nextInt(from.size())).copy());
                }
                while (grid.size() < 4) grid.add(ItemStack.EMPTY);
                Collections.shuffle(grid, random);
                var input = net.minecraft.world.item.crafting.CraftingInput.ofPositioned(2, 2, grid);
                var match = recipes.stream().filter(recipe -> recipe.matches(input.input(), null)).findFirst();
                if (match.isEmpty()) continue;
                expected = match.get().assemble(input.input());
                var left = match.get().getRemainingItems(input.input());
                var cells = new ArrayList<>(Collections.nCopies(4, ItemStack.EMPTY));
                for (int y = 0; y < input.input().height(); y++) for (int x = 0; x < input.input().width(); x++)
                    cells.set(x + input.left() + (y + input.top()) * 2, left.get(x + y * input.input().width()));
                rest = cells;
                kinds.merge(match.get().getClass().getSimpleName(), 1, Integer::sum);
            }
            for (int i = 0; i < 4; i++) a.give(1 + i, grid.get(i).copy());
            Thread.sleep(110);
            all++;
            var wanted = expected;
            boolean same = a.await(() -> ItemStack.matches(a.inventory[0], wanted), 600);
            if (!wanted.isEmpty() && same) {
                made++;
                a.windowId = 0;
                a.click(0, 8, ContainerInput.SWAP, Map.of());
                var left = rest;
                same = a.await(() -> ItemStack.matches(a.inventory[44], wanted) && java.util.stream.IntStream.range(0, 4).allMatch(i -> ItemStack.matches(a.inventory[1 + i], left.get(i))), 1500);
                a.give(44, ItemStack.EMPTY);
            }
            if (same) right++; else if (wrong.size() < 6) wrong.add(grid + " gives " + a.inventory[0] + " " + a.inventory[0].getComponentsPatch() + ", expected " + wanted + " " + wanted.getComponentsPatch() + ", remains " + rest);
        }
        check(right == all && made > 80, right + " of " + all + " grids like the game, " + made + " with a result " + kinds + " " + wrong);

        // These two need the large grid.
        var table = BlockPos.containing(a.pos).offset(2, 0, 0);
        block(a, table, "crafting_table");
        var flask = PotionContents.createItemStack(Items.LINGERING_POTION, Potions.LONG_POISON);
        var brick = stack(Items.BRICK, 1);
        var none = ItemStack.EMPTY;
        var arrow = stack(Items.ARROW, 1);
        for (var grid : List.of(List.of(arrow, arrow, arrow, arrow, flask, arrow, arrow, arrow, arrow),
            List.of(none, stack(Items.ANGLER_POTTERY_SHERD, 1), none, brick, none, stack(Items.SKULL_POTTERY_SHERD, 1), none, brick, none))) {
            for (int i = 0; i < 9; i++) a.give(36 + i, grid.get(i).copy());
            a.hold(1);
            a.send(new ServerboundPlayerInputPacket(Input.EMPTY));
            a.use(table, Direction.UP);
            a.await(() -> a.menu == MenuType.CRAFTING && !a.window.isEmpty(), 2000);
            for (int i = 0; i < 9; i++) a.click(1 + i, i, ContainerInput.SWAP, Map.of());
            var input = net.minecraft.world.item.crafting.CraftingInput.of(3, 3, grid);
            var match = recipes.stream().filter(recipe -> recipe.matches(input, null)).findFirst();
            var expected = match.isEmpty() ? none : match.get().assemble(input);
            a.expect("Large grid: " + expected + " " + expected.getComponentsPatch(), () -> !expected.isEmpty() && ItemStack.matches(a.window.get(0), expected));
            a.click(0, 0, ContainerInput.SWAP, Map.of());
            a.await(() -> a.window.get(0).isEmpty(), 1500);
            a.send(new ServerboundContainerClosePacket(a.windowId));
            a.windowId = 0;
            a.menu = null;
            if (!expected.is(Items.DECORATED_POT)) continue;

            // The pot keeps its sides as a block.
            var spot = table.offset(0, 0, 2);
            a.command("gamemode survival");
            a.await(() -> a.mode == GameType.SURVIVAL && a.inventory[36].is(Items.DECORATED_POT), 2000);
            a.hold(0);
            a.use(spot.below(), Direction.UP);
            a.expect("The pot stands", () -> a.is(spot, Blocks.DECORATED_POT));
            a.expect("It shows its sherds", () -> a.last(ClientboundBlockEntityDataPacket.class, p -> p.getPos().equals(spot) && p.getTag().toString().contains("angler_pottery_sherd")) != null);
            a.command("clear");
            a.await(() -> a.inventory[36].isEmpty(), 1500);
            a.action(ServerboundPlayerActionPacket.Action.START_DESTROY_BLOCK, spot);
            int content = index("net.minecraft.world.entity.item.ItemEntity", "DATA_ITEM");
            a.expect("Broken by hand, it keeps them", () -> { var e = find(a, EntityTypes.ITEM); return e != null && a.shown(e.getId(), content) instanceof ItemStack s && ItemStack.matches(s, expected); });
        }
        summary(a);
    }

    static ClientboundAddEntityPacket find(Client a, EntityType<?> type) {
        return a.entities.values().stream().filter(e -> e.getType() == type).max(Comparator.comparingInt(ClientboundAddEntityPacket::getId)).orElse(null);
    }

    static ClientboundAddEntityPacket meet(Client a, EntityType<?> type, int millis) throws Exception {
        a.await(() -> find(a, type) != null, millis);
        return find(a, type);
    }

    static boolean heard(Client a, String sound) {
        return a.last(ClientboundSoundPacket.class, p -> p.getSound().getRegisteredName().endsWith(sound)) != null
            || a.last(ClientboundSoundEntityPacket.class, p -> p.getSound().getRegisteredName().endsWith(sound)) != null;
    }

    /** Everything that is thrown, shot, cast or worn. */
    static void gear(String host, int port) throws Exception {
        OUT.println("Gear");
        var a = join(host, port, "Keeper", 6);
        enter(a);
        a.command("gamerule spawn_mobs false");
        a.command("time set 6000");
        a.command("gamemode survival");
        a.expect("Survival mode", () -> a.mode == GameType.SURVIVAL);
        var home = a.pos;
        var at = BlockPos.containing(home);

        // The angler needs patience, so the bait is in the water from the start.
        a.command("fill " + (at.getX() - 12) + " " + (at.getY() - 3) + " " + (at.getZ() - 12) + " " + (at.getX() - 4) + " " + (at.getY() - 1) + " " + (at.getZ() - 4) + " water");
        var b = join(host, port, "Angler", 6);
        enter(b);
        a.command("gamemode survival Angler");
        a.command("clear Angler");
        a.command("give Angler fishing_rod");
        b.await(() -> b.inventory[36].is(Items.FISHING_ROD), 3000);
        a.command("enchant Angler lure 3");
        a.command("tp Angler " + (at.getX() - 3) + " " + at.getY() + " " + (at.getZ() - 8));
        b.await(() -> b.pos.x < at.getX() - 2, 2000);
        b.hold(0);
        b.look(90, 20);
        b.useItem();
        var bobber = meet(b, EntityTypes.FISHING_BOBBER, 3000);
        check(bobber != null && bobber.getData() == b.entityId, "The bobber belongs to its angler");

        // Crossbow
        a.command("clear");
        a.command("give @s crossbow");
        a.command("give @s arrow 5");
        a.await(() -> !a.inventory[37].isEmpty(), 3000);
        a.hold(0);
        a.look(0, -20);
        Runnable draw = () -> {
            a.useItem();
            try { Thread.sleep(1500); } catch (InterruptedException e) { throw new RuntimeException(e); }
            a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        };
        Predicate<ItemStack> loaded = s -> !s.getOrDefault(DataComponents.CHARGED_PROJECTILES, net.minecraft.world.item.component.ChargedProjectiles.EMPTY).isEmpty();
        draw.run();
        a.expect("The crossbow is loaded and one arrow is gone", () -> loaded.test(a.inventory[36]) && a.count(Items.ARROW) == 4);
        check(heard(a, "item.crossbow.loading_start") && heard(a, "item.crossbow.loading_end"), "It sounds like it");
        a.useItem();
        var bolt = meet(a, EntityTypes.ARROW, 2000);
        check(bolt != null && bolt.getMovement().length() > 2.5, "A fast arrow: " + (bolt == null ? null : bolt.getMovement()));
        a.expect("The crossbow is empty again and worn", () -> !loaded.test(a.inventory[36]) && a.inventory[36].getDamageValue() == 1);
        a.command("enchant @s multishot");
        a.await(() -> a.inventory[36].isEnchanted(), 2000);
        a.log.clear();
        draw.run();
        a.await(() -> loaded.test(a.inventory[36]), 2000);
        a.useItem();
        a.expect("Three arrows at once for one", () -> a.count(Items.ARROW) == 3 && a.log.stream().filter(p -> p instanceof ClientboundAddEntityPacket e && e.getType() == EntityTypes.ARROW).count() == 3);

        // Trident
        a.take("trident", Items.TRIDENT);
        a.command("enchant @s loyalty 3");
        a.await(() -> a.inventory[36].isEnchanted(), 2000);
        a.look(0, -5);
        a.useItem();
        Thread.sleep(700);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        var spear = meet(a, EntityTypes.TRIDENT, 2000);
        check(spear != null, "The trident flies");
        check(a.await(() -> a.inventory[36].isEmpty(), 1000), "The hand is empty");
        if (spear != null) check(Byte.valueOf((byte) 3).equals(a.shown(spear.getId(), index("net.minecraft.world.entity.projectile.arrow.ThrownTrident", "ID_LOYALTY"))), "It knows whom it belongs to");
        check(a.await(() -> a.count(Items.TRIDENT) == 1, 9000), "It comes back by itself");

        // Wind charge
        a.take("wind_charge 2", Items.WIND_CHARGE);
        a.log.clear();
        a.look(0, 90);
        a.useItem();
        a.expect("Wind lifts whoever throws it at their feet", () -> a.last(ClientboundExplodePacket.class, p -> p.playerKnockback().isPresent() && p.playerKnockback().get().y > 0.3) != null);
        check(a.health == 20 && !a.block(at.below()).isAir(), "Wind neither hurts nor digs");

        // Lingering potion
        a.take("lingering_potion[potion_contents=strong_swiftness]", Items.LINGERING_POTION);
        a.look(0, 80);
        a.useItem();
        var cloud = meet(a, EntityTypes.AREA_EFFECT_CLOUD, 3000);
        check(cloud != null, "A cloud lingers");
        a.expect("A quarter of the time as effect", () -> { var e = a.effect(MobEffects.SPEED); return e != null && e.getEffectDurationTicks() == 450 && e.getEffectAmplifier() == 1; });
        int width = index("net.minecraft.world.entity.AreaEffectCloud", "DATA_RADIUS");
        if (cloud != null) a.expect("Every use makes it smaller", () -> a.shown(cloud.getId(), width) instanceof Float radius && radius < 2.6f);
        a.command("tp @s ~12 ~ ~");
        a.await(() -> a.pos.x > home.x + 11, 2000);

        // Fireworks from a crossbow, on the ground and with an elytra
        var burst = stack(Items.FIREWORK_ROCKET, 3);
        burst.set(DataComponents.FIREWORKS, new net.minecraft.world.item.component.Fireworks(1, List.of(new net.minecraft.world.item.component.FireworkExplosion(
            net.minecraft.world.item.component.FireworkExplosion.Shape.LARGE_BALL, it.unimi.dsi.fastutil.ints.IntList.of(0xFF0000), it.unimi.dsi.fastutil.ints.IntList.of(), true, true))));
        a.command("gamemode creative");
        a.await(() -> a.mode == GameType.CREATIVE, 2000);
        a.command("clear");
        a.await(() -> a.inventory[36].isEmpty(), 2000);
        a.give(36, burst.copy());
        a.give(6, stack(Items.ELYTRA, 1));
        a.hold(0);
        a.command("gamemode survival");
        a.await(() -> a.mode == GameType.SURVIVAL, 2000);
        a.log.clear();
        a.use(BlockPos.containing(a.pos).offset(2, -1, 0), Direction.UP);
        var rocket = meet(a, EntityTypes.FIREWORK_ROCKET, 2000);
        check(rocket != null, "A rocket rises from the ground");
        if (rocket != null) {
            check(a.shown(rocket.getId(), index("net.minecraft.world.entity.projectile.FireworkRocketEntity", "DATA_ID_FIREWORKS_ITEM")) instanceof ItemStack s && s.get(DataComponents.FIREWORKS).explosions().size() == 1, "It carries its star");
            check(a.await(() -> !a.entities.containsKey(rocket.getId()), 4000) && a.last(ClientboundEntityEventPacket.class, p -> true) != null, "It explodes and is gone");
        }

        a.command("tp @s ~ ~60 ~");
        double from = a.pos.y;
        a.await(() -> a.pos.y > from + 50, 2000);
        a.pos = a.pos.add(0, -0.5, 0);
        a.send(new ServerboundMovePlayerPacket.Pos(a.pos, false, false));
        var glide = new RegistryFriendlyByteBuf(io.netty.buffer.Unpooled.buffer(), a.registries);
        glide.writeVarInt(a.entityId);
        glide.writeEnum(ServerboundPlayerCommandPacket.Action.START_FALL_FLYING);
        glide.writeVarInt(0);
        a.silent = true;
        a.send(ServerboundPlayerCommandPacket.STREAM_CODEC.decode(glide));
        b.expect("Others see the wings spread", () -> b.shown(a.entityId, 0) instanceof Byte flags && (flags & 128) != 0);
        // One with a star would hurt whoever hangs on to it.
        a.await(() -> a.inventory[36].getCount() == 2, 1000);
        a.command("clear @s firework_rocket");
        a.await(() -> a.inventory[36].isEmpty(), 1000);
        a.command("give @s firework_rocket");
        a.await(() -> !a.inventory[36].isEmpty(), 1000);
        // Looking around as usual would claim to stand on the ground.
        a.yaw = 0;
        a.pitch = 30;
        a.log.clear();
        a.useItem();
        var push = meet(a, EntityTypes.FIREWORK_ROCKET, 2000);
        check(push != null, "A rocket pushes the glider");
        if (push != null) check(a.shown(push.getId(), index("net.minecraft.world.entity.projectile.FireworkRocketEntity", "DATA_ATTACHED_TO_TARGET")) instanceof OptionalInt who && who.equals(OptionalInt.of(a.entityId)), "It is attached to them");
        double floor = home.y;
        while (a.pos.y > floor + 0.01) {
            // Back and forth, so that the others do not lose sight
            a.pos = new Vec3(a.pos.x, Math.max(floor, a.pos.y - 0.45), a.pos.z + (a.pos.y > floor + 30 ? 0.9 : -0.9));
            a.send(new ServerboundMovePlayerPacket.PosRot(a.pos, 0, 30, a.pos.y <= floor, false));
            Thread.sleep(50);
        }
        a.silent = false;
        b.expect("On the ground they fold", () -> b.shown(a.entityId, 0) instanceof Byte flags && (flags & 128) == 0);
        check(a.health == 20, "A gentle landing does not hurt: " + a.health);
        a.expect("Gliding wears the wings", () -> a.inventory[6].getDamageValue() > 0);

        // Totem
        a.take("totem_of_undying", Items.TOTEM_OF_UNDYING);
        a.log.clear();
        a.command("effect give @s instant_damage 1 10");
        a.expect("The totem saves its owner", () -> a.last(ClientboundEntityEventPacket.class, p -> true) != null && a.inventory[36].isEmpty() && a.health >= 1);
        check(!a.got(ClientboundPlayerCombatKillPacket.class) && a.effect(MobEffects.REGENERATION) != null && a.effect(MobEffects.ABSORPTION) != null && a.effect(MobEffects.FIRE_RESISTANCE) != null, "They live on with three effects");

        // A thunderstorm takes a few seconds to come up.
        a.command("weather thunder");
        a.command("summon lightning_bolt ~8 ~ ~8");
        a.expect("Lightning flashes", () -> find(a, EntityTypes.LIGHTNING_BOLT) != null || a.last(ClientboundAddEntityPacket.class, p -> p.getType() == EntityTypes.LIGHTNING_BOLT) != null);
        a.expect("and is gone right away", () -> find(a, EntityTypes.LIGHTNING_BOLT) == null);

        // A crossbow also shoots rockets.
        a.command("gamemode creative");
        a.await(() -> a.mode == GameType.CREATIVE, 2000);
        a.command("clear");
        a.await(() -> a.inventory[6].isEmpty(), 2000);
        a.give(36, stack(Items.CROSSBOW, 1));
        a.give(45, burst.copy());
        a.command("gamemode survival");
        a.await(() -> a.mode == GameType.SURVIVAL, 2000);
        a.look(0, -30);
        draw.run();
        a.await(() -> loaded.test(a.inventory[36]), 1500);
        a.log.clear();
        a.useItem();
        var shot = meet(a, EntityTypes.FIREWORK_ROCKET, 2000);
        check(shot != null && a.await(() -> Boolean.TRUE.equals(a.shown(shot.getId(), 10)), 1000) && a.inventory[36].getDamageValue() == 3, "A crossbow shoots rockets and wears faster");

        // Riptide needs water, channeling a thunderstorm.
        a.command("tp @s " + (at.getX() - 6) + " " + (at.getY() - 1) + " " + (at.getZ() - 6));
        a.take("trident", Items.TRIDENT);
        a.command("enchant @s riptide 1");
        a.await(() -> a.inventory[36].isEnchanted(), 2000);
        a.useItem();
        Thread.sleep(700);
        a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
        b.expect("Riptide lets the thrower spin instead of the trident", () -> b.shown(a.entityId, index8()) instanceof Byte flags && (flags & 4) != 0);
        check(a.count(Items.TRIDENT) == 1 && find(a, EntityTypes.TRIDENT) == null, "They keep it");
        a.command("tp @s " + (at.getX() + 10) + " " + at.getY() + " " + at.getZ());
        a.await(() -> a.pos.x > at.getX() + 9, 2000);
        // In a hole it cannot run away.
        a.command("setblock " + (at.getX() + 10) + " " + (at.getY() - 1) + " " + (at.getZ() + 4) + " air");
        a.command("summon cow " + (at.getX() + 10.5) + " " + (at.getY() - 1) + " " + (at.getZ() + 4.5));
        a.log.clear();
        boolean struck = false;
        for (int i = 0; i < 5 && !struck; i++) {
            a.take("trident", Items.TRIDENT);
            a.command("enchant @s channeling");
            a.await(() -> a.inventory[36].isEnchanted(), 2000);
            var way = new Vec3(at.getX() + 10.5, at.getY() + 0.15, at.getZ() + 4.5).subtract(a.pos.add(0, 1.52, 0));
            a.look((float) Math.toDegrees(Math.atan2(-way.x, way.z)), (float) -Math.toDegrees(Math.atan2(way.y, Math.hypot(way.x, way.z))));
            a.useItem();
            Thread.sleep(700);
            a.action(ServerboundPlayerActionPacket.Action.RELEASE_USE_ITEM, BlockPos.ZERO);
            struck = a.await(() -> a.last(ClientboundAddEntityPacket.class, p -> p.getType() == EntityTypes.LIGHTNING_BOLT) != null && heard(a, "item.trident.thunder"), 1200);
        }
        check(struck, "Channeling calls down lightning on a cow");
        a.command("weather clear");

        // By now something should have bitten.
        if (bobber != null) {
            int biting = index("net.minecraft.world.entity.projectile.FishingHook", "DATA_BITING");
            boolean bit = b.await(() -> Boolean.TRUE.equals(b.shown(bobber.getId(), biting)), 25000);
            b.useItem();
            check(bit, "Something bites");
            b.expect("The catch flies to the angler", () -> Arrays.stream(b.inventory).anyMatch(s -> !s.isEmpty() && !s.is(Items.FISHING_ROD)));
            OUT.println("  Catch: " + Arrays.stream(b.inventory).filter(s -> !s.isEmpty()).toList());
            check(b.await(() -> !b.entities.containsKey(bobber.getId()), 1000) && b.got(ClientboundSetExperiencePacket.class), "The line is reeled in and gives experience");
        }
        summary(a, b);
    }

    /** Number of a metadata field */
    static int index(String type, String field) throws Exception {
        for (Class<?> c = Class.forName(type); c != null; c = c.getSuperclass()) {
            for (var f : c.getDeclaredFields()) {
                if (!f.getName().equals(field)) continue;
                f.setAccessible(true);
                return ((EntityDataAccessor<?>) f.get(null)).id();
            }
        }
        throw new NoSuchFieldException(type + "." + field);
    }

    /** Flags of living entities: hand in use, spin attack */
    static int index8() {
        try {
            return index("net.minecraft.world.entity.LivingEntity", "DATA_LIVING_ENTITY_FLAGS");
        } catch (Exception e) {
            throw new RuntimeException(e);
        }
    }

    static void touch(Client a, int entity) {
        a.send(new ServerboundInteractPacket(entity, InteractionHand.MAIN_HAND, new Vec3(0, 0.3, 0), false));
    }

    /** Boats and paintings */
    static void boats(String host, int port) throws Exception {
        OUT.println("Boats and paintings");
        var a = join(host, port, "Keeper", 6);
        enter(a);
        var b = join(host, port, "Guest", 6);
        enter(b);
        a.command("gamerule spawn_mobs false");
        a.command("gamemode survival");
        a.expect("Survival mode", () -> a.mode == GameType.SURVIVAL);
        var at = BlockPos.containing(a.pos);
        int y = at.getY();
        a.command("fill " + (at.getX() + 2) + " " + (y - 2) + " " + (at.getZ() - 6) + " " + (at.getX() + 24) + " " + (y - 1) + " " + (at.getZ() + 6) + " water");
        var water = at.offset(3, -1, 0);
        a.expect("Water", () -> a.is(water, Blocks.WATER));
        a.take("oak_boat", Items.OAK_BOAT);
        a.useAt(water);
        var boat = meet(a, EntityTypes.OAK_BOAT, 2000);
        check(boat != null && a.await(() -> a.inventory[36].isEmpty(), 1000), "The boat is in the water");
        if (boat == null) return;
        Thread.sleep(700);
        touch(a, boat.getId());
        b.expect("Someone sits in it", () -> b.last(ClientboundSetPassengersPacket.class, p -> p.getVehicle() == boat.getId() && Arrays.equals(p.getPassengers(), new int[] {a.entityId})) != null);
        a.send(new ServerboundPaddleBoatPacket(true, true));
        int oar = index("net.minecraft.world.entity.vehicle.boat.AbstractBoat", "DATA_ID_PADDLE_LEFT");
        b.expect("The oars move", () -> Boolean.TRUE.equals(b.shown(boat.getId(), oar)));
        var pos = new Vec3(boat.getX(), y - 0.45, boat.getZ());
        b.log.clear();
        a.silent = true;
        for (int i = 0; i < 40; i++) {
            pos = pos.add(0.2, 0, 0);
            a.send(new ServerboundMoveVehiclePacket(PositionAndRotation.of(pos, -90, 0), false));
            Thread.sleep(50);
        }
        check(a.last(ClientboundMoveVehiclePacket.class, p -> true) == null, "The server follows without corrections");
        double goal = pos.x;
        b.expect("Others see the trip", () -> b.last(ClientboundEntityPositionSyncPacket.class, p -> p.id() == boat.getId() && p.position().toString().contains(String.valueOf((int) goal))) != null
            || b.log.stream().filter(p -> p instanceof ClientboundMoveEntityPacket).count() > 20);
        a.send(new ServerboundPlayerInputPacket(new Input(false, false, false, false, false, true, false)));
        b.expect("The boat is empty", () -> b.last(ClientboundSetPassengersPacket.class, p -> p.getVehicle() == boat.getId() && p.getPassengers().length == 0) != null);
        a.send(new ServerboundPlayerInputPacket(Input.EMPTY));
        a.silent = false;
        Thread.sleep(300);
        for (int i = 0; i < 8; i++) {
            a.send(new ServerboundAttackPacket(boat.getId()));
            a.send(ServerboundPunchPacket.INSTANCE);
            Thread.sleep(120);
        }
        a.expect("Blows break it and give it back", () -> !a.entities.containsKey(boat.getId()) && a.count(Items.OAK_BOAT) == 1 || a.entities.values().stream().anyMatch(e -> e.getType() == EntityTypes.ITEM));

        // A chest on board
        a.command("tp @s " + at.getX() + " " + y + " " + at.getZ());
        a.await(() -> a.pos.x < at.getX() + 2, 2000);
        a.take("bamboo_chest_raft", Items.BAMBOO_CHEST_RAFT);
        a.useAt(water);
        var raft = meet(a, EntityTypes.BAMBOO_CHEST_RAFT, 2000);
        check(raft != null, "A raft with a chest");
        if (raft != null) {
            Thread.sleep(500);
            a.menu = null;
            a.send(new ServerboundPlayerInputPacket(new Input(false, false, false, false, false, true, false)));
            touch(a, raft.getId());
            a.expect("Whoever sneaks opens the chest", () -> a.menu == MenuType.GENERIC_9x3 && a.window.size() == 63);
            a.send(new ServerboundContainerClosePacket(a.windowId));
            a.send(new ServerboundPlayerInputPacket(Input.EMPTY));
        }
        a.command("summon oak_boat ~4 ~1 ~3");
        a.command("summon pig ~4 ~1.5 ~3");
        a.expect("Animals get in by themselves", () -> { var pig = find(a, EntityTypes.PIG); return pig != null && a.last(ClientboundSetPassengersPacket.class, p -> Arrays.equals(p.getPassengers(), new int[] {pig.getId()})) != null; });

        // Paintings: the client works out the wall they hang on from the position.
        var variants = a.registries.lookupOrThrow(Registries.PAINTING_VARIANT);
        int which = index("net.minecraft.world.entity.decoration.painting.Painting", "DATA_PAINTING_VARIANT_ID");
        var wall = at.offset(-3, 0, 0);
        var sizes = new TreeSet<String>();
        for (int size = 1; size <= 4; size++) {
            int half = size;
            a.command("fill " + wall.getX() + " " + y + " " + (wall.getZ() - 4) + " " + wall.getX() + " " + (y + 5) + " " + (wall.getZ() + 4) + " air");
            a.command("fill " + wall.getX() + " " + y + " " + wall.getZ() + " " + wall.getX() + " " + (y + size - 1) + " " + (wall.getZ() + size - 1) + " stone");
            a.await(() -> a.is(wall.offset(0, half - 1, half - 1), Blocks.STONE), 2000);
            a.take("painting", Items.PAINTING);
            // The picture extends to the left and up from the clicked block if its size is even.
            a.use(wall.offset(0, (size - 1) / 2, size / 2), Direction.EAST);
            var picture = meet(a, EntityTypes.PAINTING, 2000);
            check(picture != null, "A picture on a wall of " + size + "x" + size);
            if (picture == null) continue;
            a.await(() -> a.shown(picture.getId(), which) != null, 1000);
            var variant = ((Holder<?>) a.shown(picture.getId(), which)).value() instanceof net.minecraft.world.entity.decoration.painting.PaintingVariant v ? v : null;
            sizes.add(variant.width() + "x" + variant.height());
            check(variant.width() == Math.min(size, 4) && variant.height() == Math.min(size, 4) || size == 2 && variant.area() == 4 || size == 3 && variant.area() == 9 || size == 4 && variant.area() == 16, "The largest one that fits: " + variant.width() + "x" + variant.height());
            check(Direction.from3DDataValue(picture.getData()) == Direction.EAST, "It faces the room");
            a.command("setblock " + wall.getX() + " " + (y + (size - 1) / 2) + " " + (wall.getZ() + size / 2) + " air");
            a.expect("Without the wall it falls", () -> !a.entities.containsKey(picture.getId()));
        }
        OUT.println("  Sizes: " + sizes);
        summary(a, b);
    }

    static void crypto(String host, int port) throws Exception {
        OUT.println("Encrypted login");
        var asked = new ConcurrentLinkedQueue<String>();
        var service = com.sun.net.httpserver.HttpServer.create(new InetSocketAddress("127.0.0.1", port + 1000), 0);
        service.createContext("/session/minecraft/hasJoined", exchange -> {
            asked.add(exchange.getRequestURI().getQuery());
            boolean known = exchange.getRequestURI().getQuery().contains("username=Known&");
            byte[] body = known ? """
                {"id":"0123456789abcdef0123456789abcdef","name":"Bekannt","properties":[{"name":"textures","value":"QUJD","signature":"REVG"}]}
                """.getBytes() : new byte[0];
            exchange.sendResponseHeaders(known ? 200 : 204, known ? body.length : -1);
            if (known) exchange.getResponseBody().write(body);
            exchange.close();
        });
        service.start();
        var b = join(host, port, "Known", 3);
        enter(b);
        check(asked.contains("username=Known&serverId=" + b.serverHash), "Session hash matches the client's");
        check(b.profile.id().toString().equals("01234567-89ab-cdef-0123-456789abcdef"), "ID from the login service: " + b.profile.id());
        check(b.profile.properties().get("textures").stream().anyMatch(p -> p.value().equals("QUJD") && "REVG".equals(p.signature())), "Skin from the login service");
        b.send(new ServerboundChatPacket("Hello", Instant.now(), 0L, Optional.empty(), new LastSeenMessages.Update(0, new BitSet(20), (byte) 0)));
        b.expect("Chat over the encrypted connection", () -> b.told("Hello"));
        // Whoever plays with an account registers a key and signs with it.
        var generator = java.security.KeyPairGenerator.getInstance("RSA");
        generator.initialize(2048);
        var key = new net.minecraft.world.entity.player.ProfilePublicKey.Data(Instant.now().plusSeconds(3600), generator.generateKeyPair().getPublic(), new byte[512]);
        b.send(new net.minecraft.network.protocol.game.ServerboundChatSessionUpdatePacket(new net.minecraft.network.chat.RemoteChatSession.Data(UUID.randomUUID(), key)));
        var signature = new net.minecraft.network.chat.MessageSignature(new byte[256]);
        var seen = new LastSeenMessages.Update(0, new BitSet(20), (byte) 0);
        b.send(new ServerboundChatPacket("With signature", Instant.now(), 5L, Optional.of(signature), seen));
        b.expect("Signed message", () -> b.told("With signature"));
        var signed = new net.minecraft.commands.arguments.ArgumentSignatures(java.util.List.of(new net.minecraft.commands.arguments.ArgumentSignatures.Entry("action", signature)));
        b.send(new net.minecraft.network.protocol.game.ServerboundChatCommandSignedPacket("me waves", Instant.now(), 5L, signed, seen));
        b.expect("Signed command", () -> b.told("waves"));
        b.send(new net.minecraft.network.protocol.game.ServerboundChatAckPacket(2));
        b.send(new ServerboundChatPacket("Still there", Instant.now(), 6L, Optional.empty(), seen));
        b.expect("The game continues afterwards", () -> b.closed == null && b.told("Still there"));
        var a = join(host, port, "Unknown", 5);
        a.await(() -> a.closed != null || a.playing, 20000);
        check(!a.playing && a.closed != null && a.seen.containsKey("ClientboundLoginDisconnectPacket"), "Rejection arrived readable: " + a.closed);
    }

    /** Reads the saved world with the classes of the installation and compares it with what the client sees. */
    static void save(Path original, Client client) throws Exception {
        OUT.println("Saved world");
        // On a copy, because opening a region file can change it.
        var world = Files.createTempDirectory(Path.of("").toAbsolutePath(), "world");
        try (var files = Files.walk(original)) {
            for (var file : files.toList()) {
                var target = world.resolve(original.relativize(file).toString());
                if (Files.isDirectory(file)) Files.createDirectories(target);
                else if (!file.getFileName().toString().endsWith(".lock")) Files.copy(file, target);
            }
        }
        var ops = client.registries.createSerializationContext(NbtOps.INSTANCE);
        var root = NbtIo.readCompressed(world.resolve("level.dat"), NbtAccounter.unlimitedHeap());
        check(root.getCompound("Data").isPresent(), "level.dat readable");
        var region = world.resolve("dimensions/minecraft/overworld/region");
        int chunks = 0, sections = 0, compared = 0, lights = 0;
        var entities = new TreeMap<String, Integer>();
        var height = LevelHeightAccessor.create(-64, 384);
        try (var files = Files.list(region)) {
            for (Path file : files.toList()) {
                var info = new RegionStorageInfo("check", Level.OVERWORLD, "chunk");
                try (var data = new RegionFile(info, file, region, false)) {
                    for (int i = 0; i < 1024; i++) {
                        String[] parts = file.getFileName().toString().split("\\.");
                        var pos = new ChunkPos(Integer.parseInt(parts[1]) * 32 + i % 32, Integer.parseInt(parts[2]) * 32 + i / 32);
                        try (var in = data.getChunkDataInputStream(pos)) {
                            if (in == null) continue;
                            var chunk = SerializableChunkData.parse(height, client.containers, NbtIo.read(in));
                            chunks++;
                            if (!chunk.chunkPos().equals(pos) || !chunk.chunkStatus().toString().contains("full") || !chunk.lightCorrect()) problem("Chunk " + pos + ": " + chunk.chunkStatus());
                            if (chunk.heightmaps().size() < 3) problem("Height maps: " + chunk.heightmaps().keySet());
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
                                    if (x != other.getBlockState(j & 15, j >> 8, j >> 4 & 15)) { problem("Chunk " + pos + " differs: " + x); break; }
                                }
                            }
                            for (var tag : chunk.blockEntities()) {
                                String id = tag.getStringOr("id", "?");
                                entities.merge(id, 1, Integer::sum);
                                for (var entry : tag.getListOrEmpty("Items")) {
                                    var parsed = ItemStack.CODEC.parse(ops, entry);
                                    if (parsed.isError()) problem("Contents of " + id + ": " + parsed.error().get().message());
                                }
                            }
                        }
                    }
                }
            }
        }
        check(chunks > 0 && compared > 1000, chunks + " chunks with " + sections + " sections read, " + compared + " of them compared block by block, " + lights + " with light");
        check(entities.size() >= 2, "Additional data: " + entities);
        try (var files = Files.list(world.resolve("players/data"))) {
            for (Path file : files.filter(f -> f.toString().endsWith(".dat")).toList()) {
                var tag = NbtIo.readCompressed(file, NbtAccounter.unlimitedHeap());
                int read = 0;
                for (var entry : tag.getListOrEmpty("Inventory")) {
                    var parsed = ItemStack.CODEC.parse(ops, entry);
                    if (parsed.isError()) problem("Item " + entry + ": " + parsed.error().get().message());
                    else if (parsed.getOrThrow().is(Items.DIAMOND_SWORD)) {
                        check(client.encode(parsed.getOrThrow()).equals(client.encode(client.inventory[39])), "Sword in player.dat complete: " + entry);
                    }
                    read++;
                }
                check(tag.getListOrEmpty("Pos").size() == 3 && read > 0, "player.dat: " + read + " items read");
            }
        }
    }
}
