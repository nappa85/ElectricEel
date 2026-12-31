const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const script = path.join(__dirname, "../../tools/apply-translations.py");

const catalogue = (language, messages) => `<?xml version="1.0" encoding="utf-8"?>
<TS version="2.1"${language ? ` language="${language}"` : ""}>
${messages.map(([context, source, translation]) => `  <context>
    <name>${context}</name>
    <message>
      <source>${source}</source>
      <translation${translation === undefined ? ' type="unfinished"' : ""}>${translation ?? ""}</translation>
    </message>
  </context>`).join("\n")}
</TS>
`;

// The translation of `source` in `context` after merging the template
// `template` into a language file holding `translated`.
function merged(template, translated) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ee-ts-"));
    try {
        fs.writeFileSync(path.join(dir, "harbour-electric-eel.ts"), catalogue(null, template));
        fs.writeFileSync(path.join(dir, "harbour-electric-eel_it.ts"), catalogue("it", translated));
        execFileSync("python3", ["-I", script, dir], { stdio: "pipe" });
        return fs.readFileSync(path.join(dir, "harbour-electric-eel_it.ts"), "utf8");
    } finally {
        fs.rmSync(dir, { recursive: true, force: true });
    }
}

test("a string moved to another file keeps its translation", () => {
    // "Lock" moved from FirstPage to a component: its context changed.
    const out = merged([["LockButton", "Lock"]], [["FirstPage", "Lock", "Blocca"]]);
    assert.match(out, /<source>Lock<\/source>\s*<translation>Blocca<\/translation>/);
});

test("a source translated differently in two contexts is not guessed", () => {
    // "Climate" as a category and as a status: which one fits is not known.
    const out = merged([["CoverPage", "Climate"]],
        [["FirstPage", "Climate", "Clima"], ["CategoryPage", "Climate", "Climatizzazione"]]);
    assert.match(out, /<source>Climate<\/source>\s*<translation type="unfinished"/);
});
