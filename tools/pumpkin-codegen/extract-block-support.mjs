// Convert the exact server's SupportProbe TSV into deduplicated block support data.
// Run from the engine checkout: node tools/pumpkin-codegen/extract-block-support.mjs <probe.tsv>
import fs from "node:fs";

const source = JSON.parse(fs.readFileSync("assets/blocks.json", "utf8"));
const states = source.blocks.flatMap(block => block.states).sort((a, b) => a.id - b.id);
const lines = fs.readFileSync(process.argv[2], "utf8").split(/\r?\n/).filter(Boolean);
if (states.length !== lines.length) throw new Error("State registry size mismatch");

const records = [], shapes = [], stateRecords = [];
const shapeIds = new Map(), recordIds = new Map();
for (const [i, line] of lines.entries()) {
    const [id, center, full, offset, geometry] = line.split("\t");
    if (Number(id) !== i || states[i].id !== i) throw new Error("State registry order mismatch");
    if (Number(full) !== (states[i].side_flags & 63) ||
        (Number(center) & 3) !== (states[i].side_flags >> 6)) {
        throw new Error("Vanilla support flags disagree at state " + id);
    }
    const boxes = geometry ? geometry.split(";").map(box => box.split(",").map(Number)) : [];
    if (boxes.some(box => box.length !== 6 || box.some(n => !Number.isFinite(n)))) {
        throw new Error("Invalid support shape at state " + id);
    }
    const key = JSON.stringify(boxes);
    if (!shapeIds.has(key)) {
        shapeIds.set(key, shapes.length);
        shapes.push(boxes);
    }
    const record = [shapeIds.get(key), Number(center), offset === "true"];
    const recordKey = JSON.stringify(record);
    if (!recordIds.has(recordKey)) {
        recordIds.set(recordKey, records.length);
        records.push(record);
    }
    stateRecords.push(recordIds.get(recordKey));
}
fs.writeFileSync("assets/block_support_shapes.json", JSON.stringify({ shapes, records, states: stateRecords }) + "\n");
console.log({ states: stateRecords.length, shapes: shapes.length, records: records.length });
