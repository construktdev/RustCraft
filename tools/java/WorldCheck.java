import com.mojang.serialization.Lifecycle;
import java.io.PrintStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.UUID;
import java.util.stream.Collectors;
import net.minecraft.SharedConstants;
import net.minecraft.core.BlockPos;
import net.minecraft.core.MappedRegistry;
import net.minecraft.core.RegistryAccess;
import net.minecraft.core.registries.Registries;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.nbt.IntArrayTag;
import net.minecraft.nbt.NbtAccounter;
import net.minecraft.nbt.NbtIo;
import net.minecraft.nbt.NbtOps;
import net.minecraft.resources.RegistryDataLoader;
import net.minecraft.server.Bootstrap;
import net.minecraft.server.RegistryLayer;
import net.minecraft.server.packs.PackType;
import net.minecraft.server.packs.repository.ServerPacksSource;
import net.minecraft.server.packs.resources.MultiPackResourceManager;
import net.minecraft.tags.TagLoader;
import net.minecraft.util.datafix.DataFixers;
import net.minecraft.world.Difficulty;
import net.minecraft.world.clock.ClockState;
import net.minecraft.world.clock.PackedClockStates;
import net.minecraft.world.clock.WorldClocks;
import net.minecraft.world.flag.FeatureFlags;
import net.minecraft.world.level.ChunkPos;
import net.minecraft.world.level.GameType;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.LevelHeightAccessor;
import net.minecraft.world.level.LevelSettings;
import net.minecraft.world.level.WorldDataConfiguration;
import net.minecraft.world.level.block.Blocks;
import net.minecraft.world.level.chunk.PalettedContainerFactory;
import net.minecraft.world.level.chunk.storage.RegionFile;
import net.minecraft.world.level.chunk.storage.RegionStorageInfo;
import net.minecraft.world.level.chunk.storage.SerializableChunkData;
import net.minecraft.world.level.dimension.LevelStem;
import net.minecraft.world.level.gamerules.GameRule;
import net.minecraft.world.level.gamerules.GameRuleMap;
import net.minecraft.world.level.gamerules.GameRules;
import net.minecraft.world.level.levelgen.FlatLevelSource;
import net.minecraft.world.level.levelgen.WorldGenSettings;
import net.minecraft.world.level.levelgen.WorldOptions;
import net.minecraft.world.level.levelgen.flat.FlatLayerInfo;
import net.minecraft.world.level.levelgen.flat.FlatLevelGeneratorSettings;
import net.minecraft.world.level.levelgen.presets.WorldPresets;
import net.minecraft.world.level.saveddata.WeatherData;
import net.minecraft.world.level.storage.LevelData;
import net.minecraft.world.level.storage.LevelResource;
import net.minecraft.world.level.storage.LevelStorageSource;
import net.minecraft.world.level.storage.PrimaryLevelData;
import net.minecraft.world.level.storage.SavedDataStorage;

/**
 * Prueft mit den Klassen des installierten Spiels, ob Welten austauschbar sind.
 *
 * <pre>
 * create ORDNER NAME VORLAGE [flat]  legt eine Welt so an, wie es das Spiel tut, mit den Chunks aus VORLAGE
 * show ORDNER NAME                   zeigt, was das Spiel aus einer Welt liest
 * compare ORDNER NAME VORLAGE        vergleicht die Chunks zweier Welten
 * </pre>
 *
 * Der Classpath besteht aus dem Client-JAR und seinen Bibliotheken, wie sie in der
 * Versionsdatei des Launchers stehen.
 */
public class WorldCheck {
    /** Das Spiel lenkt System.out in sein Protokoll um. */
    static final PrintStream OUT = System.out;
    static final String REGION = "dimensions/minecraft/overworld/region";

    static RegistryAccess registries;
    static RegionStorageInfo info;

    public static void main(String[] args) throws Exception {
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();
        info = new RegionStorageInfo("pruefung", Level.OVERWORLD, "chunk");
        registries = load();
        var folder = Path.of(args[1]);
        switch (args[0]) {
            case "create" -> create(folder, args[2], Path.of(args[3]), args.length > 4);
            case "show" -> show(folder, args[2]);
            case "compare" -> compare(folder.resolve(args[2]), Path.of(args[3]));
            default -> throw new IllegalArgumentException(args[0]);
        }
        System.exit(0);
    }

    static RegistryAccess load() {
        var packs = ServerPacksSource.createVanillaTrustedRepository();
        packs.reload();
        packs.setSelected(List.of("vanilla"));
        var resources = new MultiPackResourceManager(PackType.SERVER_DATA, packs.openAllSelected());
        var layers = RegistryLayer.createRegistryAccess();
        var tags = TagLoader.loadTagsForExistingRegistries(resources, layers.getLayer(RegistryLayer.STATIC));
        var known = TagLoader.buildUpdatedLookups(layers.getAccessForLoading(RegistryLayer.WORLD), tags);
        var world = RegistryDataLoader.load(resources, known, RegistryDataLoader.WORLD_REGISTRIES, Runnable::run).join();
        return layers.replaceFrom(RegistryLayer.WORLD, world).compositeAccess();
    }

    static <T> void copy(GameRules from, GameRuleMap to, GameRule<T> rule) {
        to.set(rule, from.get(rule));
    }

    static void create(Path folder, String name, Path model, boolean flat) throws Exception {
        try (var access = LevelStorageSource.createDefault(folder).createAccess(name)) {
            var difficulty = new LevelSettings.DifficultySettings(Difficulty.HARD, false, true);
            var settings = new LevelSettings("Echte Welt", GameType.ADVENTURE, difficulty, true, WorldDataConfiguration.DEFAULT);
            @SuppressWarnings("deprecation")
            var level = new PrimaryLevelData(settings, PrimaryLevelData.SpecialWorldProperty.NONE, Lifecycle.stable());
            level.setGameTime(123456);
            level.setInitialized(true);
            level.setModdedInfo("vanilla", false);
            level.setSpawn(LevelData.RespawnData.of(Level.OVERWORLD, new BlockPos(8, 90, -8), 90f, 5f));
            access.saveDataTag(level, new UUID(1, 2));

            var data = access.getLevelPath(LevelResource.DATA);
            try (var storage = new SavedDataStorage(data, DataFixers.getDataFixer(), registries)) {
                var dimensions = WorldPresets.createNormalWorldDimensions(registries);
                if (flat) {
                    var biomes = registries.lookupOrThrow(Registries.BIOME);
                    var layers = List.of(new FlatLayerInfo(2, Blocks.BEDROCK), new FlatLayerInfo(30, Blocks.SANDSTONE), new FlatLayerInfo(1, Blocks.SAND));
                    var desert = biomes.getOrThrow(net.minecraft.world.level.biome.Biomes.DESERT);
                    var base = FlatLevelGeneratorSettings.getDefault(biomes, registries.lookupOrThrow(Registries.STRUCTURE_SET), registries.lookupOrThrow(Registries.PLACED_FEATURE));
                    dimensions = dimensions.replaceOverworldGenerator(registries, new FlatLevelSource(base.withBiomeAndLayers(layers, base.structureOverrides(), desert)));
                }
                storage.set(WorldGenSettings.TYPE, new WorldGenSettings(new WorldOptions(-4242424242L, true, false), dimensions));
                var rules = new GameRules(FeatureFlags.VANILLA_SET);
                rules.set(GameRules.KEEP_INVENTORY, true, null);
                rules.set(GameRules.RANDOM_TICK_SPEED, 7, null);
                rules.set(GameRules.SPAWN_MOBS, false, null);
                var map = GameRuleMap.of(rules.availableRules());
                rules.availableRules().forEach(rule -> copy(rules, map, rule));
                storage.set(GameRuleMap.TYPE, map);
                storage.set(WeatherData.TYPE, new WeatherData(0, 5000, 6000, true, false));
                storage.saveAndJoin();
            }
            var clocks = registries.lookupOrThrow(Registries.WORLD_CLOCK);
            var states = new PackedClockStates(Map.of(
                clocks.getOrThrow(WorldClocks.OVERWORLD), new ClockState(31000, 0f, 1f, false),
                clocks.getOrThrow(WorldClocks.THE_END), new ClockState(777, 0f, 2f, true)));
            var file = new CompoundTag();
            file.put("data", PackedClockStates.CODEC.encodeStart(registries.createSerializationContext(NbtOps.INSTANCE), states).getOrThrow());
            file.putInt("DataVersion", version());
            NbtIo.writeCompressed(file, data.resolve("minecraft/world_clocks.dat"));
        }

        // Jeder Chunk der Vorlage geht einmal durch Leser und Schreiber des Spiels.
        var region = folder.resolve(name).resolve(REGION);
        Files.createDirectories(region);
        int count = 0;
        for (var entry : chunks(model).entrySet()) {
            var pos = entry.getKey();
            var target = region.resolve("r." + (pos.x() >> 5) + "." + (pos.z() >> 5) + ".mca");
            var tag = entry.getValue().write();
            try (var out = new RegionFile(info, target, region, false); var stream = out.getChunkDataOutputStream(pos)) {
                NbtIo.write(tag, stream);
            }
            count++;
        }

        // Ein Spielstand mit Angaben, die nur das Spiel kennt.
        var player = new CompoundTag();
        player.putInt("DataVersion", version());
        player.putFloat("Health", 13f);
        player.putInt("XpLevel", 21);
        player.putInt("Score", 4711);
        player.putInt("DeathTime", 0);
        player.put("LastDeathLocation", tag("{dimension:\"minecraft:the_nether\",pos:[I;1,2,3]}"));
        player.put("respawn", tag("{dimension:\"minecraft:the_nether\",pos:[I;7,8,9]}"));
        player.put("recipeBook", tag("{recipes:[\"minecraft:torch\"],toBeDisplayed:[]}"));
        player.put("Inventory", tag("{l:[{Slot:0b,id:\"minecraft:compass\",count:3}]}").getListOrEmpty("l"));
        player.put("Pos", tag("{l:[4.5d,90.0d,-3.5d]}").getListOrEmpty("l"));
        player.put("Rotation", tag("{l:[15.0f,20.0f]}").getListOrEmpty("l"));
        player.putString("Dimension", "minecraft:overworld");
        var players = folder.resolve(name).resolve("players/data");
        Files.createDirectories(players);
        var id = UUID.nameUUIDFromBytes("OfflinePlayer:Bot0".getBytes(java.nio.charset.StandardCharsets.UTF_8));
        NbtIo.writeCompressed(player, players.resolve(id + ".dat"));
        OUT.println("angelegt mit " + count + " Chunks");
    }

    static CompoundTag tag(String text) throws Exception {
        return net.minecraft.nbt.TagParser.parseCompoundFully(text);
    }

    static int version() {
        return SharedConstants.getCurrentVersion().dataVersion().version();
    }

    static Map<ChunkPos, SerializableChunkData> chunks(Path world) throws Exception {
        var out = new TreeMap<ChunkPos, SerializableChunkData>((a, b) -> a.x() != b.x() ? a.x() - b.x() : a.z() - b.z());
        var containers = PalettedContainerFactory.create(registries);
        var height = LevelHeightAccessor.create(-64, 384);
        // Auf einer Kopie, denn das Oeffnen einer Regionsdatei kann sie veraendern.
        var copy = Files.createTempDirectory(Path.of("").toAbsolutePath(), "region");
        try (var files = Files.list(world.resolve(REGION))) {
            for (var original : files.toList()) {
                var file = Files.copy(original, copy.resolve(original.getFileName().toString()));
                String[] parts = file.getFileName().toString().split("\\.");
                if (!parts[parts.length - 1].equals("mca")) continue;
                try (var data = new RegionFile(info, file, copy, false)) {
                    for (int i = 0; i < 1024; i++) {
                        var pos = new ChunkPos(Integer.parseInt(parts[1]) * 32 + i % 32, Integer.parseInt(parts[2]) * 32 + i / 32);
                        try (var in = data.getChunkDataInputStream(pos)) {
                            if (in != null) out.put(pos, SerializableChunkData.parse(height, containers, NbtIo.read(in)));
                        }
                    }
                }
            }
        }
        return out;
    }

    /** Oeffnet die Welt auf demselben Weg wie das Spiel. */
    static void show(Path folder, String name) throws Exception {
        try (var access = LevelStorageSource.createDefault(folder).createAccess(name)) {
            var tag = access.getUnfixedDataTag(false);
            var config = LevelStorageSource.readDataConfig(tag);
            var stems = new MappedRegistry<LevelStem>(Registries.LEVEL_STEM, Lifecycle.stable()).freeze();
            var all = LevelStorageSource.getLevelDataAndDimensions(access, tag, config, stems, registries);
            var world = all.worldDataAndGenSettings().data();
            var gen = all.worldDataAndGenSettings().genSettings();
            var level = world.overworldData();
            OUT.println("name=" + world.getLevelName());
            OUT.println("mode=" + world.getGameType().getName());
            OUT.println("cheats=" + world.isAllowCommands());
            OUT.println("difficulty=" + world.getDifficulty().getSerializedName() + " locked=" + world.isDifficultyLocked() + " hardcore=" + world.isHardcore());
            OUT.println("brands=" + String.join(",", world.getKnownServerBrands()) + " modded=" + world.wasModded());
            OUT.println("owner=" + world.getSinglePlayerUUID());
            OUT.println("age=" + level.getGameTime() + " initialized=" + level.isInitialized());
            OUT.println("spawn=" + level.getRespawnData().pos().toShortString() + " yaw=" + level.getRespawnData().yaw());
            OUT.println("seed=" + gen.options().seed() + " structures=" + gen.options().generateStructures());
            OUT.println("dimensions=" + gen.dimensions().levels().stream().map(key -> key.identifier().toString()).sorted().collect(Collectors.joining(",")));
            if (gen.dimensions().overworld() instanceof FlatLevelSource source) {
                var layers = source.settings().getLayersInfo().stream().map(l -> l.getHeight() + "*" + l.getBlockState().getBlock().getDescriptionId());
                OUT.println("flat=" + layers.collect(Collectors.joining(",")) + " biome=" + source.settings().getBiome().unwrapKey().orElseThrow().identifier());
            } else {
                OUT.println("terrain=" + gen.dimensions().overworld().getClass().getSimpleName());
            }
            var rules = LevelStorageSource.readExistingSavedData(access, registries, GameRuleMap.TYPE).getOrThrow();
            OUT.println("rules=" + rules.size() + " keep_inventory=" + rules.get(GameRules.KEEP_INVENTORY) + " random_tick_speed=" + rules.get(GameRules.RANDOM_TICK_SPEED)
                + " spawn_mobs=" + rules.get(GameRules.SPAWN_MOBS) + " pvp=" + rules.get(GameRules.PVP) + " advance_time=" + rules.get(GameRules.ADVANCE_TIME));
            var weather = LevelStorageSource.readExistingSavedData(access, registries, WeatherData.TYPE).getOrThrow();
            OUT.println("weather=raining:" + weather.isRaining() + " thundering:" + weather.isThundering() + " time:" + weather.getRainTime());
            var clocks = NbtIo.readCompressed(access.getLevelPath(LevelResource.DATA).resolve("minecraft/world_clocks.dat"), NbtAccounter.unlimitedHeap());
            var states = PackedClockStates.CODEC.parse(registries.createSerializationContext(NbtOps.INSTANCE), clocks.get("data")).getOrThrow();
            states.clocks().entrySet().stream()
                .map(e -> "clock " + e.getKey().unwrapKey().orElseThrow().identifier() + "=" + e.getValue()).sorted().forEach(OUT::println);
        }
        try (var files = Files.list(folder.resolve(name).resolve("players/data"))) {
            for (var file : files.filter(f -> f.toString().endsWith(".dat")).toList()) {
                var player = NbtIo.readCompressed(file, NbtAccounter.unlimitedHeap());
                OUT.println("player=" + player.getFloatOr("Health", -1) + " level=" + player.getIntOr("XpLevel", -1) + " score=" + player.getIntOr("Score", -1)
                    + " death=" + player.get("LastDeathLocation") + " respawn=" + player.get("respawn") + " book=" + player.get("recipeBook")
                    + " abilities=" + player.get("abilities") + " items=" + player.get("Inventory"));
            }
        }
    }

    static void compare(Path a, Path b) throws Exception {
        var left = chunks(a);
        var right = chunks(b);
        int same = 0, different = 0, lights = 0, darker = 0, missing = 0, fields = 0;
        var examples = new java.util.ArrayList<String>();
        for (var entry : left.entrySet()) {
            var other = right.get(entry.getKey());
            if (other == null) { missing++; continue; }
            boolean equal = true;
            var sections = other.sectionData().stream().collect(Collectors.toMap(SerializableChunkData.SectionData::y, s -> s));
            for (var section : entry.getValue().sectionData()) {
                var twin = sections.get(section.y());
                if (section.chunkSection() != null) {
                    for (int i = 0; i < 4096; i++) {
                        int x = i & 15, y = i >> 8, z = i >> 4 & 15;
                        var p = section.chunkSection().getBlockState(x, y, z);
                        var q = twin == null || twin.chunkSection() == null ? Blocks.AIR.defaultBlockState() : twin.chunkSection().getBlockState(x, y, z);
                        fields++;
                        if (p != q) {
                            equal = false;
                            if (examples.size() < 6) examples.add(entry.getKey() + " " + x + "," + (section.y() * 16 + y) + "," + z + ": " + p + " statt " + q);
                        }
                    }
                }
                if (twin != null && section.skyLight() != null && twin.skyLight() != null) {
                    lights++;
                    if (!java.util.Arrays.equals(section.skyLight().getData(), twin.skyLight().getData())) darker++;
                }
            }
            if (entry.getValue().blockEntities().size() != other.blockEntities().size()) {
                equal = false;
                examples.add(entry.getKey() + ": " + entry.getValue().blockEntities().size() + " statt " + other.blockEntities().size() + " Zusatzdaten");
            }
            if (equal) same++; else different++;
        }
        OUT.println("verglichen=" + (same + different) + " gleich=" + same + " anders=" + different + " fehlend=" + missing + " felder=" + fields + " licht=" + lights + " licht_anders=" + darker);
        examples.forEach(e -> OUT.println("  " + e));
    }
}
