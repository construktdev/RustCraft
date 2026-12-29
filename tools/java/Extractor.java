import java.io.BufferedWriter;
import java.lang.reflect.Modifier;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.jar.JarFile;

import net.minecraft.SharedConstants;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.core.registries.BuiltInRegistries;
import net.minecraft.network.syncher.EntityDataAccessor;
import net.minecraft.network.syncher.EntityDataSerializers;
import net.minecraft.resources.RegistryDataLoader;
import net.minecraft.server.Bootstrap;
import net.minecraft.server.packs.PackType;
import net.minecraft.server.packs.repository.ServerPacksSource;
import net.minecraft.server.packs.resources.MultiPackResourceManager;
import net.minecraft.world.effect.MobEffect;
import net.minecraft.world.entity.EntityType;
import net.minecraft.world.entity.EntityTypes;
import net.minecraft.world.entity.LivingEntity;
import net.minecraft.world.entity.ai.attributes.DefaultAttributes;
import net.minecraft.world.item.alchemy.Potion;
import net.minecraft.world.level.EmptyBlockGetter;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.SupportType;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.levelgen.Heightmap;
import net.minecraft.world.phys.AABB;
import net.minecraft.world.phys.shapes.VoxelShape;

/**
 * RustCraft extractor.
 *
 * Reads technical values (IDs, hardness, light levels, collision boxes) through the public
 * API of the locally installed game version, plus the pieces of the structures. It is started
 * by `rustcraft setup` in source launcher mode and writes a single JSON file. Textures, texts,
 * sounds and program parts are left out.
 *
 * Usage: java -cp <classpath> Extractor.java <output file>
 */
public final class Extractor {
    private static final int FLAG_AIR = 1;
    private static final int FLAG_FULL_OPAQUE = 1 << 1;
    private static final int FLAG_MOTION_BLOCKING = 1 << 2;
    private static final int FLAG_MOTION_BLOCKING_NO_LEAVES = 1 << 3;
    private static final int FLAG_REPLACEABLE = 1 << 4;
    private static final int FLAG_RANDOM_TICK = 1 << 5;
    private static final int FLAG_FLUID_SOURCE = 1 << 6;
    private static final int FLAG_SKY_PROPAGATES = 1 << 7;
    private static final int FLAG_NEEDS_TOOL = 1 << 8;
    private static final int FLAG_FLAMMABLE = 1 << 9;
    private static final int FLAG_SOLID = 1 << 10;
    private static final int FLAG_FULL_COLLISION = 1 << 11;
    private static final int FLAG_CONDUCTOR = 1 << 12;
    private static final int FLAG_SIGNAL = 1 << 13;
    private static final int FLAG_SPAWNABLE = 1 << 14;
    private static final int FLAG_SUFFOCATING = 1 << 15;

    public static void main(String[] args) throws Exception {
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();

        StringBuilder out = new StringBuilder(4 << 20);
        var version = SharedConstants.getCurrentVersion();
        out.append("{\"version\":{\"id\":");
        quote(out, version.id());
        out.append(",\"protocol\":").append(version.protocolVersion());
        out.append(",\"data\":").append(version.dataVersion().version()).append("},\"synchronized_registries\":[");
        boolean first = true;
        for (var data : RegistryDataLoader.SYNCHRONIZED_REGISTRIES) {
            if (!first) out.append(',');
            first = false;
            quote(out, data.key().identifier().toString());
        }

        out.append("],\"blocks\":[");
        first = true;
        for (Block block : BuiltInRegistries.BLOCK) {
            if (!first) out.append(',');
            first = false;
            BlockState def = block.defaultBlockState();
            var sound = def.getSoundType();
            out.append("{\"name\":");
            quote(out, BuiltInRegistries.BLOCK.getKey(block).toString());
            out.append(",\"kind\":");
            quote(out, block.getClass().getSimpleName());
            out.append(",\"default\":").append(Block.getId(def));
            out.append(",\"item\":").append(BuiltInRegistries.ITEM.getId(block.asItem()));
            out.append(",\"resistance\":").append(num(block.getExplosionResistance()));
            out.append(",\"friction\":").append(num(block.getFriction()));
            out.append(",\"sound_volume\":").append(num(sound.getVolume()));
            out.append(",\"sound_pitch\":").append(num(sound.getPitch()));
            out.append(",\"sound_break\":").append(BuiltInRegistries.SOUND_EVENT.getId(sound.getBreakSound()));
            out.append(",\"sound_place\":").append(BuiltInRegistries.SOUND_EVENT.getId(sound.getPlaceSound()));
            int entity = -1;
            for (BlockEntityType<?> type : BuiltInRegistries.BLOCK_ENTITY_TYPE) {
                if (type.isValid(def)) {
                    entity = BuiltInRegistries.BLOCK_ENTITY_TYPE.getId(type);
                    break;
                }
            }
            out.append(",\"instrument\":");
            quote(out, def.instrument().getSerializedName());
            out.append(",\"measurable\":").append(def.hasAnalogOutputSignal());
            out.append(",\"block_entity\":").append(entity).append('}');
        }

        // Per state: [flags, light, dampening, fluid, fluid amount, hardness, shape index,
        // supporting faces, color on maps, reaction to pistons]
        Map<String, Integer> shapeIndex = new LinkedHashMap<>();
        shapeIndex.put("[]", 0);
        out.append("],\"states\":[");
        int count = Block.BLOCK_STATE_REGISTRY.size();
        for (int id = 0; id < count; id++) {
            BlockState state = Block.stateById(id);
            if (id > 0) out.append(',');
            int flags = 0;
            if (state.isAir()) flags |= FLAG_AIR;
            if (state.isSolidRender()) flags |= FLAG_FULL_OPAQUE;
            if (Heightmap.Types.MOTION_BLOCKING.isOpaque().test(state)) flags |= FLAG_MOTION_BLOCKING;
            if (Heightmap.Types.MOTION_BLOCKING_NO_LEAVES.isOpaque().test(state)) flags |= FLAG_MOTION_BLOCKING_NO_LEAVES;
            if (state.canBeReplaced()) flags |= FLAG_REPLACEABLE;
            if (state.isRandomlyTicking()) flags |= FLAG_RANDOM_TICK;
            if (state.getFluidState().isSource()) flags |= FLAG_FLUID_SOURCE;
            if (state.propagatesSkylightDown()) flags |= FLAG_SKY_PROPAGATES;
            if (state.requiresCorrectToolForDrops()) flags |= FLAG_NEEDS_TOOL;
            if (state.ignitedByLava()) flags |= FLAG_FLAMMABLE;
            if (state.isSolid()) flags |= FLAG_SOLID;
            if (state.isCollisionShapeFullBlock(EmptyBlockGetter.INSTANCE, BlockPos.ZERO)) flags |= FLAG_FULL_COLLISION;
            if (state.isRedstoneConductor(EmptyBlockGetter.INSTANCE, BlockPos.ZERO)) flags |= FLAG_CONDUCTOR;
            if (state.isSignalSource()) flags |= FLAG_SIGNAL;
            if (state.isValidSpawn(EmptyBlockGetter.INSTANCE, BlockPos.ZERO, EntityTypes.ZOMBIE)) flags |= FLAG_SPAWNABLE;
            if (state.isSuffocating(EmptyBlockGetter.INSTANCE, BlockPos.ZERO)) flags |= FLAG_SUFFOCATING;

            // Six bits each: full face, center, rigid rim
            int sturdy = 0;
            SupportType[] kinds = {SupportType.FULL, SupportType.CENTER, SupportType.RIGID};
            for (int kind = 0; kind < kinds.length; kind++) {
                for (Direction side : Direction.values()) {
                    if (state.isFaceSturdy(EmptyBlockGetter.INSTANCE, BlockPos.ZERO, side, kinds[kind])) {
                        sturdy |= 1 << (kind * 6 + side.get3DDataValue());
                    }
                }
            }

            String fluidName = BuiltInRegistries.FLUID.getKey(state.getFluidState().getType()).getPath();
            int fluid = fluidName.contains("water") ? 1 : fluidName.contains("lava") ? 2 : 0;

            String shape;
            try {
                shape = describe(state.getCollisionShape(EmptyBlockGetter.INSTANCE, BlockPos.ZERO));
            } catch (RuntimeException e) {
                shape = "[]";
            }
            Integer index = shapeIndex.get(shape);
            if (index == null) {
                index = shapeIndex.size();
                shapeIndex.put(shape, index);
            }

            out.append('[').append(flags)
                .append(',').append(state.getLightEmission())
                .append(',').append(state.getLightDampening())
                .append(',').append(fluid)
                .append(',').append(state.getFluidState().getAmount())
                .append(',').append(num(state.getDestroySpeed(EmptyBlockGetter.INSTANCE, BlockPos.ZERO)))
                .append(',').append(index)
                .append(',').append(sturdy)
                .append(',').append(state.getMapColor(EmptyBlockGetter.INSTANCE, BlockPos.ZERO).id)
                .append(',').append(state.getPistonPushReaction().ordinal()).append(']');
        }

        out.append("],\"shapes\":[");
        out.append(String.join(",", new ArrayList<>(shapeIndex.keySet())));

        out.append("],\"entities\":[");
        first = true;
        for (EntityType<?> type : BuiltInRegistries.ENTITY_TYPE) {
            if (!first) out.append(',');
            first = false;
            out.append("{\"name\":");
            quote(out, BuiltInRegistries.ENTITY_TYPE.getKey(type).toString());
            out.append(",\"width\":").append(num(type.getWidth()));
            out.append(",\"height\":").append(num(type.getHeight()));
            out.append(",\"category\":");
            quote(out, type.getCategory().getName());
            out.append(",\"eyes\":").append(num(type.getDimensions().eyeHeight()));
            out.append(",\"fireproof\":").append(type.fireImmune());
            out.append(",\"attributes\":{");
            if (DefaultAttributes.hasSupplier(type)) {
                @SuppressWarnings("unchecked")
                var values = DefaultAttributes.getSupplier((EntityType<? extends LivingEntity>) type);
                boolean start = true;
                for (var attribute : BuiltInRegistries.ATTRIBUTE) {
                    var holder = BuiltInRegistries.ATTRIBUTE.wrapAsHolder(attribute);
                    if (!values.hasAttribute(holder)) continue;
                    if (!start) out.append(',');
                    start = false;
                    quote(out, holder.getRegisteredName());
                    out.append(':').append(num(values.getBaseValue(holder)));
                }
            }
            out.append("}}");
        }

        out.append("],\"fields\":{");
        describeFields(out);

        out.append("},\"effects\":[");
        first = true;
        for (MobEffect effect : BuiltInRegistries.MOB_EFFECT) {
            if (!first) out.append(',');
            first = false;
            out.append("{\"name\":");
            quote(out, BuiltInRegistries.MOB_EFFECT.getKey(effect).toString());
            out.append(",\"color\":").append(effect.getColor());
            out.append(",\"instant\":").append(effect.isInstantaneous());
            // Modifiers of attributes for level 1, they grow linearly.
            StringBuilder list = new StringBuilder();
            effect.createModifiers(0, (attribute, modifier) -> {
                if (list.length() > 0) list.append(',');
                list.append('[');
                quote(list, attribute.getRegisteredName());
                list.append(',').append(num(modifier.amount())).append(',').append(modifier.operation().id()).append(']');
            });
            out.append(",\"attributes\":[").append(list).append("]}");
        }

        out.append("],\"potions\":[");
        first = true;
        for (Potion potion : BuiltInRegistries.POTION) {
            if (!first) out.append(',');
            first = false;
            out.append("{\"name\":");
            quote(out, BuiltInRegistries.POTION.getKey(potion).toString());
            out.append(",\"effects\":[");
            boolean start = true;
            for (var effect : potion.getEffects()) {
                if (!start) out.append(',');
                start = false;
                out.append('[').append(BuiltInRegistries.MOB_EFFECT.getId(effect.getEffect().value()))
                    .append(',').append(effect.getDuration())
                    .append(',').append(effect.getAmplifier()).append(']');
            }
            out.append("]}");
        }

        out.append("],\"templates\":{");
        first = true;
        var pack = ServerPacksSource.createVanillaPackSource().fullResources();
        var resources = new MultiPackResourceManager(PackType.SERVER_DATA, List.of(pack));
        var parts = resources.listResources("structure", name -> name.getPath().endsWith(".nbt"));
        for (var part : parts.entrySet()) {
            if (!first) out.append(',');
            first = false;
            String path = part.getKey().getPath();
            quote(out, path.substring("structure/".length(), path.length() - ".nbt".length()));
            try (var stream = part.getValue().open()) {
                out.append(":\"").append(Base64.getEncoder().encodeToString(stream.readAllBytes())).append('"');
            }
        }
        out.append("}}");

        try (BufferedWriter writer = Files.newBufferedWriter(Path.of(args[0]), StandardCharsets.UTF_8)) {
            writer.append(out);
        }
        System.out.println("EXTRACT-OK states=" + count + " shapes=" + shapeIndex.size());
        System.exit(0);
    }

    /** Index and serializer of the metadata fields the client receives about entities. */
    private static void describeFields(StringBuilder out) throws Exception {
        boolean first = true;
        var source = Path.of(EntityType.class.getProtectionDomain().getCodeSource().getLocation().toURI());
        try (var jar = new JarFile(source.toFile())) {
            for (var entries = jar.entries(); entries.hasMoreElements(); ) {
                String name = entries.nextElement().getName();
                if (!name.startsWith("net/minecraft/world/entity/") || !name.endsWith(".class") || name.contains("$")) continue;
                if (name.endsWith("-info.class")) continue;
                Class<?> type = Class.forName(name.substring(0, name.length() - 6).replace('/', '.'));
                for (var field : type.getDeclaredFields()) {
                    if (field.getType() != EntityDataAccessor.class || !Modifier.isStatic(field.getModifiers())) continue;
                    field.setAccessible(true);
                    var accessor = (EntityDataAccessor<?>) field.get(null);
                    if (!first) out.append(',');
                    first = false;
                    quote(out, type.getSimpleName() + "." + field.getName());
                    out.append(":[").append(accessor.id()).append(',')
                        .append(EntityDataSerializers.getSerializedId(accessor.serializer())).append(']');
                }
            }
        }
    }

    private static String describe(VoxelShape shape) {
        if (shape.isEmpty()) return "[]";
        List<AABB> boxes = shape.toAabbs();
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < boxes.size(); i++) {
            AABB b = boxes.get(i);
            if (i > 0) sb.append(',');
            sb.append('[').append(num(b.minX)).append(',').append(num(b.minY)).append(',').append(num(b.minZ))
                .append(',').append(num(b.maxX)).append(',').append(num(b.maxY)).append(',').append(num(b.maxZ)).append(']');
        }
        return sb.append(']').toString();
    }

    private static String num(double value) {
        if (Double.isNaN(value) || Double.isInfinite(value)) return "0";
        double rounded = Math.round(value * 100000.0) / 100000.0;
        return rounded == Math.rint(rounded) ? Long.toString((long) rounded) : Double.toString(rounded);
    }

    private static void quote(StringBuilder out, String text) {
        out.append('"').append(text.replace("\\", "\\\\").replace("\"", "\\\"")).append('"');
    }
}
