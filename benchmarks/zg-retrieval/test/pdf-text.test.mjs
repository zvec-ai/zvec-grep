import test from "node:test";
import assert from "node:assert/strict";
import {
  textTokens,
  containsTokens,
  matchSpans,
} from "../pdf/text-normalize.mjs";
import { score } from "../pdf/score.mjs";
import { protocolFor, PROTOCOL } from "../pdf/run.mjs";
import { summarize } from "../pdf/report.mjs";

const gold = {
  path: "a.pdf",
  page: 1,
  alternatives: [{ annotator: 0, boxes: [[0, 0, 1, 1]] }],
};
const reference = (spans = ["not 17.5%"]) =>
  new Map([
    [
      "a.pdf\0" + "1",
      {
        ...gold,
        alternatives: [
          {
            annotator: 0,
            boxes: [
              {
                box: [0, 0, 1, 1],
                status: "verified_geometry",
                word_count: spans.length,
                spans: spans.map((text, i) => ({ text, word_indices: [i] })),
              },
            ],
          },
        ],
      },
    ],
  ]);
const item = (rank, source, patch = {}) => ({
  rank,
  path: "a.pdf",
  pages: [1],
  boxes: [{ page: 1, box: [0, 0, 1, 1] }],
  source,
  ...patch,
});
test("file/page ranking stays native while text ignores diagnostic page bounds", () => {
  const items = [
    item(1, "not 17.5%", { path: "b.pdf" }),
    item(2, "not 17.5%", { pages: [2], boxes: [] }),
    item(3, "not 17.5%"),
  ];
  const s = score(items, [gold], reference());
  assert.equal(s.file.rr_at_10, 1 / 2);
  assert.equal(s.page.rr_at_10, 1 / 3);
  assert.equal(s.entity.rr_at_10, 1 / 2);
  assert.equal(s.entity.recall_at_5, 1);
  assert.throws(
    () => score([item(2, "not 17.5%")], [gold], reference()),
    /consecutive/,
  );
});
test("unknown Source in one repetition is not averaged as zero", () => {
  const calls = Array.from({ length: 5 }, (_, i) => {
    const items = [item(1, i === 0 ? null : "not 17.5%")];
    return {
      task_id: "one",
      mode: "hybrid",
      execution_status: "success",
      items,
      score: score(items, [gold], reference()),
      elapsed_ms: 1,
    };
  });
  const s = summarize(
    {
      integrity: "verified",
      protocol: { ...PROTOCOL, modes: ["hybrid"] },
      calls,
    },
    { tasks: [{ id: "one" }] },
  )[0];
  assert.equal(s.page.recall_at_10, 1);
  assert.equal(s.entity.recall_at_10, null);
  assert.equal(s.entity.metric_eligible_tasks.recall_at_10, 0);
});
test("v4 preserves missing negation, percentages, digits, decimals and negative signs", () => {
  const ref = reference(["not -0.2% in 2025"]);
  for (const source of [
    "-0.2% in 2025",
    "not 0.2% in 2025",
    "not -0.2 in 2025",
    "not -2% in 2025",
    "not -0.2% in 2024",
  ])
    assert.equal(score([item(1, source)], [gold], ref).entity.recall_at_10, 0);
  assert.equal(
    score([item(1, "not −0.2 % in 2025")], [gold], ref).entity.recall_at_10,
    1,
  );
});
test("v4 normalizes layout without losing word boundaries or numerical value", () => {
  assert.deepEqual(textTokens("130 000"), textTokens("130,000"));
  assert.deepEqual(textTokens("sup- porting"), textTokens("supporting"));
  assert.deepEqual(
    textTokens(
      "### **Support** [<u>policy</u>](https://example.test) (<sup>49</sup>)",
      { source: true },
    ),
    textTokens("Support policy (49)"),
  );
  assert.ok(!containsTokens(textTokens("notable"), textTokens("not able")));
  assert.ok(!containsTokens(textTokens("115.7%"), textTokens("15.7%")));
  assert.ok(!containsTokens(textTokens("jobseekers"), textTokens("seekers")));
});
test("v4 text passes despite wrong/missing entity boxes or cited page", () => {
  for (const patch of [
    { boxes: [] },
    { boxes: [{ page: 1, box: [0, 0.9, 1, 1] }] },
    { pages: [2], boxes: [] },
  ])
    assert.equal(
      score([item(1, "not 17.5%", patch)], [gold], reference()).entity
        .recall_at_10,
      1,
    );
  assert.equal(
    score([item(1, "wrong")], [gold], reference()).entity.recall_at_10,
    0,
  );
  assert.equal(
    score([item(1, "not 17.5%", { path: "b.pdf" })], [gold], reference()).entity
      .recall_at_10,
    0,
  );
});
test("v4 does not pool entities or accept only the answer while losing a title", () => {
  const ref = reference(["Document title", "130 000 to 145 000"]);
  assert.equal(
    score([item(1, "130000 to 145000")], [gold], ref).entity.recall_at_10,
    0,
  );
  assert.equal(
    score([item(1, "Document title"), item(2, "130000 to 145000")], [gold], ref)
      .entity.recall_at_10,
    0,
  );
  assert.equal(
    score([item(1, "Document title\n130000 to 145000")], [gold], ref).entity
      .recall_at_10,
    1,
  );
});
test("v4 requires every full span with distinct occurrences; column order may differ", () => {
  assert.equal(
    matchSpans(textTokens("one two"), [textTokens("one"), textTokens("one")])
      .status,
    "miss",
  );
  assert.equal(
    matchSpans(textTokens("one one"), [textTokens("one"), textTokens("one")])
      .status,
    "match",
  );
  assert.equal(
    matchSpans(textTokens("second paragraph. first paragraph."), [
      textTokens("first paragraph."),
      textTokens("second paragraph."),
    ]).status,
    "match",
  );
  assert.equal(
    matchSpans(textTokens("alpha inserted beta"), [textTokens("alpha beta")])
      .status,
    "miss",
  );
});
test("v4 never mixes partial annotators", () => {
  const t = {
    ...gold,
    alternatives: [
      {
        annotator: 0,
        boxes: [
          [0, 0, 0.4, 1],
          [0.4, 0, 0.6, 1],
        ],
      },
      {
        annotator: 1,
        boxes: [
          [0.6, 0, 0.8, 1],
          [0.8, 0, 1, 1],
        ],
      },
    ],
  };
  const ref = new Map([
    [
      "a.pdf\0" + "1",
      {
        ...t,
        alternatives: t.alternatives.map((a, ai) => ({
          annotator: a.annotator,
          boxes: a.boxes.map((box, bi) => ({
            box,
            status: "verified_geometry",
            word_count: 1,
            spans: [
              {
                word_indices: [ai * 2 + bi],
                text: ["red", "blue", "green", "yellow"][ai * 2 + bi],
              },
            ],
          })),
        })),
      },
    ],
  ]);
  assert.equal(score([item(1, "red yellow")], [t], ref).entity.recall_at_10, 0);
  assert.equal(score([item(1, "red blue")], [t], ref).entity.recall_at_10, 1);
});
test("v4 unknown references/sources are not zero; earlier unknown affects MRR", () => {
  const s = score([item(1, null), item(2, "not 17.5%")], [gold], reference());
  assert.equal(s.entity.rr_at_10, null);
  assert.equal(s.entity.recall_at_1, null);
  assert.equal(s.entity.recall_at_5, 1);
  assert.equal(
    score([item(1, "any")], [gold], new Map()).entity.recall_at_10,
    null,
  );
  assert.equal(score([], [gold], new Map()).entity.recall_at_10, 0);
});
test("Bekko is the default model and explicit overrides stay local", () => {
  assert.equal(
    protocolFor("local/bekko-256-int8").model,
    "local/bekko-256-int8",
  );
  assert.equal(PROTOCOL.model, "local/bekko-256-int8");
  assert.equal(protocolFor().model, PROTOCOL.model);
  assert.throws(() => protocolFor(""));
});
test("v4 requires visually transcribed text and rejects reference coordinate drift", () => {
  const ref = reference(["PES Network Stakeholder Conference"]);
  const b = ref.get("a.pdf\0" + "1").alternatives[0].boxes[0];
  b.status = "verified_visual";
  b.word_count = 0;
  b.spans[0].word_indices = [];
  assert.equal(
    score([item(1, "PES Network")], [gold], ref).entity.recall_at_10,
    0,
  );
  assert.equal(
    score([item(1, "PES Network Stakeholder Conference")], [gold], ref).entity
      .recall_at_10,
    1,
  );
  b.box = [0, 0, 0.5, 1];
  assert.throws(
    () => score([item(1, "PES Network Stakeholder Conference")], [gold], ref),
    /reference Gold drift/,
  );
});
