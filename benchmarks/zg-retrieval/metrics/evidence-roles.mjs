import { entityMatch } from "./entities.mjs";

// A separate diagnostic on selected questions. Keep these roles and
// cross-file alternatives out of the published Entity target lists.
const swe = "gold/qa-pairs-v1.json";
const du = "expansion/gold/duretrieval.json";
const reviews = new Map([
  [
    "astropy:38",
    {
      source: swe,
      // Either implementation shows the shift before polynomial evaluation.
      alternatives: ["SIP.evaluate", "sip_compute"],
    },
  ],
  [
    "xarray:32",
    {
      source: swe,
      // A Pandas factory can load data. The coordinate-transform index
      // uses lazy adapters with a different materialization path.
      support: (target) => target.symbol === "PandasIndex.from_variables",
      // This test demonstrates the sequence, but measures no performance.
      example: {
        source: "gold/v1/xarray-32.json",
        id: "factory-pattern-test",
        symbol: "test_set_xindex_factory_method_pattern",
        path: "xarray/tests/test_indexes.py",
        start_line: 771,
        end_line: 782,
      },
    },
  ],
  [
    "pylint:10",
    {
      source: swe,
      // The helper checks class-local AssignName and recurses over bases.
      example: {
        source: "gold/v1/pylint-10.json",
        id: "annotation-node-discriminator",
        symbol: "is_attribute_typed_annotation",
        path: "pylint/checkers/utils.py",
        start_line: 1731,
        end_line: 1752,
      },
    },
  ],
  [
    "Q07",
    {
      source: "expansion/gold/aacr.json",
      support: (target) => target.role === "bridge",
    },
  ],
  [
    "b6c7f92a161053116e216da1e53f9be8",
    {
      source: du,
      // This passage describes only Casio. The others compare both brands.
      support: (target) => target.id === "ee674063a879bd2cf48225e92d8c2316",
    },
  ],
  [
    "e8221a1951cf82d67fa29bbd4ac9b367",
    {
      source: du,
      added: {
        "1daf29056ab6714e5739ea5cbb06b937":
          "expansion/gold/corrections-duretrieval-v2.json",
      },
      // Two copies of the same description of the two damage types.
      alternatives: [
        "13b78fdcbdabc90199aebe6bb6ad5a23",
        "519e79968252ccacac8e8c1d3f00e508",
      ],
    },
  ],
]);

function groupsFor(review, targets) {
  const direct = [];
  const support = review.example ? [[{ ...review.example }]] : [];
  const alternatives = [];
  for (const target of targets) {
    const { id, symbol, path, start_line, end_line, start_byte, end_byte } =
      target;
    const span = {
      source: review.added?.[id] ?? review.source,
      id,
      ...(symbol ? { symbol } : {}),
      path,
      start_line,
      end_line,
      ...(review.source === swe ? {} : { start_byte, end_byte }),
    };
    if (review.support?.(target)) support.push([span]);
    else if (review.alternatives?.includes(symbol ?? id))
      alternatives.push(span);
    else direct.push([span]);
  }
  if (alternatives.length) direct.push(alternatives);
  return { direct_groups: direct, support_groups: support };
}

function recall(calls, groups, requireBytes) {
  if (calls.length !== 5 || !groups.length) return null;
  // Use the group as the matching ID so repeats and alternatives get one
  // vote. A verified hit resolves uncertainty about another member.
  const targets = groups.flatMap((group, id) =>
    group.map((span) => ({ ...span, id })),
  );
  let total = 0;
  for (const call of calls) {
    if (
      !call.items ||
      call.status === "failed" ||
      call.status === "harness_invalid" ||
      (call.execution_status !== undefined &&
        call.execution_status !== "success")
    )
      return null;
    const found = new Set();
    const unknown = new Set();
    for (const item of call.items) {
      if (item.rank > 10) break;
      const match = entityMatch(item, targets, requireBytes);
      for (const id of match.hits) found.add(id);
      for (const id of match.possible) unknown.add(id);
    }
    for (const id of unknown) if (!found.has(id)) return null;
    total += found.size / groups.length;
  }
  return total / calls.length;
}

/** Read source labels only. Each group is a single vote with one or more alternatives. */
export function reviewedEvidence(calls, taskId, pair) {
  const review = reviews.get(taskId);
  if (!review || !pair) return undefined;
  const groups = groupsFor(review, pair.entity_targets);
  const requireBytes = review.source !== swe;
  return {
    direct_recall_at_10: recall(calls, groups.direct_groups, requireBytes),
    support_recall_at_10: recall(calls, groups.support_groups, requireBytes),
    ...groups,
  };
}
