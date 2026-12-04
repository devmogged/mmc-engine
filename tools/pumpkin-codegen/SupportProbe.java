import java.io.*;
import java.nio.file.*;
import java.util.*;
import net.minecraft.SharedConstants;
import net.minecraft.server.Bootstrap;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.world.level.EmptyBlockGetter;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.SupportType;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.AABB;

// Read-only data preparation for #1675. Run against the exact 26.3 server jar.
class SupportProbe {
    static String boxes(List<AABB> boxes) {
        StringJoiner list = new StringJoiner(";");
        for (AABB b : boxes) {
            list.add(b.minX+","+b.minY+","+b.minZ+","+b.maxX+","+b.maxY+","+b.maxZ);
        }
        return list.toString();
    }

    public static void main(String[] args) throws Exception {
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();
        var world = EmptyBlockGetter.INSTANCE;
        var pos = BlockPos.ZERO;
        var other = new BlockPos(17, 64, -31);
        int count = 0, positionDependent = 0;
        Set<String> supportImplementations = new TreeSet<>();
        Set<String> offsetMismatches = new TreeSet<>();
        try (var out = Files.newBufferedWriter(Path.of(args[0]))) {
            for (BlockState state : Block.BLOCK_STATE_REGISTRY) {
                var shape = state.getBlockSupportShape(world, pos);
                var alternate = state.getBlockSupportShape(world, other);
                var offset = state.getOffset(pos);
                var otherOffset = state.getOffset(other);
                int center = 0, full = 0;
                boolean dependent = false;
                StringJoiner faces = new StringJoiner("\t");
                for (Direction d : Direction.values()) {
                    if (state.isFaceSturdy(world, pos, d, SupportType.CENTER)) center |= 1 << d.ordinal();
                    if (state.isFaceSturdy(world, pos, d, SupportType.FULL)) full |= 1 << d.ordinal();
                    String a = boxes(shape.getFaceShape(d).toAabbs());
                    String b = boxes(alternate.getFaceShape(d).toAabbs());
                    dependent |= !a.equals(b);
                    faces.add(a);
                }
                if (dependent) positionDependent++;
                // Undo the deterministic state offset only when the sampled shape
                // actually moves with it, rather than assuming every offset block does.
                var base = shape;
                if (dependent) {
                    base = shape.move(-offset.x, -offset.y, -offset.z);
                    var otherBase = alternate.move(-otherOffset.x, -otherOffset.y, -otherOffset.z);
                    if (!boxes(base.toAabbs()).equals(boxes(otherBase.toAabbs()))) {
                        offsetMismatches.add(state.getBlock().getClass().getName());
                    }
                }
                for (Class<?> c = state.getBlock().getClass(); c != null; c = c.getSuperclass()) {
                    if (Arrays.stream(c.getDeclaredMethods()).anyMatch(m -> m.getName().equals("getBlockSupportShape"))) {
                        supportImplementations.add(c.getName());
                        break;
                    }
                }
                out.write(Block.getId(state)+"\t"+center+"\t"+full+"\t"+dependent+"\t"+boxes(shape.toAabbs())+"\t"+faces+"\n");
                count++;
            }
        }
        System.err.println("states="+count+" positionDependent="+positionDependent);
        System.err.println("supportImplementations="+supportImplementations);
        System.err.println("offsetMismatches="+offsetMismatches);
    }
}
