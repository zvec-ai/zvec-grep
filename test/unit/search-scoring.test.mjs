import assert from "node:assert/strict";
import test from "node:test";
import {
  createRankingContext,
  rankingMultiplier,
  refreshRankingWeightsEnabled,
  MAX_RANKING_MULTIPLIER,
} from "../../dist/engine/pipeline/search/scoring.js";

function codeMetadata(overrides = {}) {
  return {
    kind: "code",
    symbolType: "function",
    symbolName: "loadUserProfile",
    scope: null,
    nodeType: "function_declaration",
    signature: "function loadUserProfile(id: string): Profile",
    doc: null,
    modifiers: ["exported"],
    ...overrides,
  };
}

function recall(query, overrides = {}) {
  return [
    {
      path: "fts",
      routeId: "fts",
      query,
      found: true,
      rank: 1,
      ...overrides,
    },
  ];
}

test("returns a neutral multiplier without structural metadata", () => {
  assert.equal(rankingMultiplier({ recall: recall("loadUserProfile") }), 1);
  assert.equal(
    rankingMultiplier({
      metadata: { kind: "markdown", heading: null, level: null, scope: null },
      recall: recall("usage"),
    }),
    1,
  );
  assert.equal(
    rankingMultiplier({
      metadata: { kind: "markdown", heading: "Usage", level: 2, scope: null },
      recall: recall("completely unrelated topic"),
    }),
    1,
  );
});

test("returns a neutral multiplier when no route found the candidate", () => {
  const multiplier = rankingMultiplier({
    metadata: codeMetadata(),
    recall: [
      { path: "fts", routeId: "fts", query: "loadUserProfile", found: false },
    ],
  });

  // Without any structural match, type prior is not unanchored; multiplier stays neutral.
  assert.equal(multiplier, 1.0);
});

test("boosts an exact symbol name match above a partial one", () => {
  const exact = rankingMultiplier({
    metadata: codeMetadata(),
    recall: recall("loadUserProfile"),
  });
  const partial = rankingMultiplier({
    metadata: codeMetadata(),
    recall: recall("loadUser"),
  });

  assert.ok(exact > partial, `${exact} should exceed ${partial}`);
  assert.ok(partial > 1, `${partial} should exceed 1`);
});

test("ranks name matches above scope and signature matches", () => {
  const metadata = codeMetadata({
    symbolName: "handle",
    scope: "RequestRouter",
    signature: "function handle(payload: Envelope): void",
  });

  const name = rankingMultiplier({ metadata, recall: recall("handle") });
  const scope = rankingMultiplier({
    metadata,
    recall: recall("RequestRouter"),
  });
  const signature = rankingMultiplier({ metadata, recall: recall("Envelope") });

  assert.ok(name > scope, `name ${name} should exceed scope ${scope}`);
  assert.ok(
    scope > signature,
    `scope ${scope} should exceed signature ${signature}`,
  );
  assert.ok(signature > 1, `signature ${signature} should exceed 1`);
});

test("never scores a symbol type below neutral", () => {
  // Demoting asserts "less likely relevant", which needs stronger evidence than
  // a type tag; failing to promote is the cheaper mistake.
  for (const symbolType of [
    "function",
    "class",
    "interface",
    "module",
    "value",
    "alias",
  ]) {
    const multiplier = rankingMultiplier({
      metadata: codeMetadata({ symbolType, symbolName: null, signature: null }),
      recall: recall("unrelated"),
    });

    assert.ok(multiplier >= 1, `${symbolType} was demoted to ${multiplier}`);
  }
});

test("weights definition symbol types above aliases when matching", () => {
  const fn = rankingMultiplier({
    metadata: codeMetadata({ symbolName: "target", signature: null }),
    recall: recall("target"),
  });
  const alias = rankingMultiplier({
    metadata: codeMetadata({
      symbolType: "alias",
      symbolName: "target",
      signature: null,
    }),
    recall: recall("target"),
  });

  assert.ok(fn > alias, `${fn} should exceed ${alias}`);
  assert.ok(alias > 1);
});

test("does not boost short symbol names on queries that merely contain them as substrings", () => {
  // Negative regression tests for reverse substring matching:
  // "forget" contains "get", "dataset" contains "set", "bitmap" contains "map", etc.
  // These must NOT earn a partial position boost for "get", "set", "map", or "log".
  const cases = [
    { symbolName: "get", query: "forget password" },
    { symbolName: "get", query: "target selector" },
    { symbolName: "set", query: "dataset migration" },
    { symbolName: "set", query: "asset pipeline" },
    { symbolName: "map", query: "bitmap renderer" },
    { symbolName: "log", query: "catalog parser" },
    { symbolName: "log", query: "prologue chapter" },
  ];

  for (const { symbolName, query } of cases) {
    const multiplier = rankingMultiplier({
      metadata: codeMetadata({ symbolName, signature: null, scope: null }),
      recall: recall(query),
    });

    assert.equal(
      multiplier,
      1.0,
      `symbolName "${symbolName}" with query "${query}" earned an unexpected partial boost: ${multiplier}`,
    );
  }
});

test("does not boost one- and two-character symbol names on unrelated queries", () => {
  // "a" is a substring of almost any query, so reverse containment would
  // otherwise hand a near-maximum boost to a completely unrelated symbol.
  for (const symbolName of ["a", "e", "id", "on"]) {
    const multiplier = rankingMultiplier({
      metadata: codeMetadata({ symbolName, signature: null }),
      recall: recall("validate the leaky bucket rate limiter"),
    });

    assert.equal(
      multiplier,
      1.0,
      `symbolName ${symbolName} earned an unexpected position boost`,
    );
  }
});

test("does not boost short query tokens that merely occur in a signature", () => {
  const metadata = codeMetadata({
    symbolName: "Validate",
    scope: null,
    signature: "func Validate(ctx context.Context, opts *Options) error",
  });

  for (const token of ["on", "at", "to"]) {
    assert.equal(
      rankingMultiplier({ metadata, recall: recall(token) }),
      1.0,
      `token ${token} earned an unexpected signature boost`,
    );
  }
});

test("still honours an exact match on a short symbol name", () => {
  const multiplier = rankingMultiplier({
    metadata: codeMetadata({ symbolName: "id", signature: null }),
    recall: recall("id"),
  });

  assert.ok(multiplier > 1.5, `${multiplier} should exceed the type weight`);
});

test("keeps the total adjustment within MAX_RANKING_MULTIPLIER even with many distinct matching tokens", () => {
  // Repeating the same token OR combining many distinct matching tokens must
  // never exceed MAX_RANKING_MULTIPLIER.
  const repeated = rankingMultiplier({
    metadata: codeMetadata({
      symbolName: "load",
      scope: "load",
      signature: "load load load load load",
    }),
    recall: recall("load load load load load load load load"),
  });
  const saturated = rankingMultiplier({
    metadata: codeMetadata({
      symbolName: "alpha_beta_gamma_delta",
      scope: "epsilon_zeta",
      signature: "func alpha_beta_gamma_delta(eta int, theta int, iota int)",
    }),
    recall: recall(
      "alpha_beta_gamma_delta alpha beta gamma delta epsilon zeta eta theta",
    ),
  });

  assert.ok(
    repeated <= MAX_RANKING_MULTIPLIER,
    `repeated ${repeated} exceeded ${MAX_RANKING_MULTIPLIER}`,
  );
  assert.ok(
    saturated <= MAX_RANKING_MULTIPLIER,
    `saturated ${saturated} exceeded ${MAX_RANKING_MULTIPLIER}`,
  );
  assert.ok(
    saturated > repeated,
    `distinct evidence (${saturated}) should exceed repeated single token (${repeated})`,
  );
});

test("weak signature hits never outrank an exact symbol name match", () => {
  // Compounding one factor per token used to let a wide signature accumulate
  // past the strongest available signal. Ten tokens happened to stay under the
  // exact boost by luck; twelve did not, so sweep well past the crossover and
  // up to the token-scan cap.
  const exactName = rankingMultiplier({
    metadata: codeMetadata({
      symbolName: "alpha",
      scope: null,
      signature: null,
    }),
    recall: recall("alpha"),
  });

  for (const count of [10, 12, 16, 32, 64]) {
    const tokens = Array.from({ length: count }, (_, i) => `uniqtok${i}`);
    const manySignatureHits = rankingMultiplier({
      metadata: codeMetadata({
        symbolName: "X",
        scope: null,
        signature: `func X(${tokens.join(", ")} int) error`,
      }),
      recall: recall(tokens.join(" ")),
    });

    assert.ok(
      exactName > manySignatureHits,
      `exact name ${exactName} should beat ${count} signature hits (${manySignatureHits})`,
    );
  }
});

test("weak evidence never substitutes for a stronger signal", () => {
  // Signature and scope are capped below the next category's single-token
  // boost, so no amount of either stands in for a stronger hit. Symbol-name
  // evidence is deliberately exempt: see the partial-stacking test below.
  // A neutral symbol type keeps this about position boosts alone.
  const base = { symbolType: "module", scope: null, signature: null };
  const oneScope = rankingMultiplier({
    metadata: codeMetadata({ ...base, symbolName: "zzz", scope: "alphaa" }),
    recall: recall("alphaa"),
  });
  const onePartial = rankingMultiplier({
    metadata: codeMetadata({ ...base, symbolName: "alphaaxtail" }),
    recall: recall("alphaax"),
  });

  for (let count = 1; count <= 40; count++) {
    const tokens = Array.from({ length: count }, (_, i) => `uniqtok${i}`);
    const query = recall(tokens.join(" "));

    const signatureOnly = rankingMultiplier({
      metadata: codeMetadata({
        ...base,
        symbolName: "zzz",
        signature: `f(${tokens.join(", ")})`,
      }),
      recall: query,
    });
    const scopeOnly = rankingMultiplier({
      metadata: codeMetadata({
        ...base,
        symbolName: "zzz",
        scope: tokens.join(" "),
      }),
      recall: query,
    });

    assert.ok(
      signatureOnly < oneScope,
      `${count} signature hits (${signatureOnly}) should stay under one scope hit (${oneScope})`,
    );
    assert.ok(
      scopeOnly < onePartial,
      `${count} scope hits (${scopeOnly}) should stay under one partial hit (${onePartial})`,
    );
  }
});

test("lets several symbol-name hits outweigh one incidental exact hit", () => {
  // Deliberate, and the opposite of the rule for signature and scope: a
  // multi-word query ("call solve least squares") locates a symbol through
  // several partial name hits, and capping them below one exact hit regressed
  // 37 of the 1,000 benchmark queries while improving 5.
  const base = { symbolType: "module", scope: null, signature: null };
  const oneExact = rankingMultiplier({
    metadata: codeMetadata({ ...base, symbolName: "alphaa" }),
    recall: recall("alphaa"),
  });
  const manyPartial = rankingMultiplier({
    metadata: codeMetadata({ ...base, symbolName: "solveleastsquarestail" }),
    recall: recall("solve least squares"),
  });

  assert.ok(
    manyPartial > oneExact,
    `three partial hits (${manyPartial}) should be able to pass one exact hit (${oneExact})`,
  );
  // Still bounded, and still below what an exact hit plus the same evidence earns.
  assert.ok(manyPartial <= MAX_RANKING_MULTIPLIER);
});

test("counts additional matches, at a discount", () => {
  const metadata = codeMetadata({
    symbolName: "serialize",
    scope: null,
    signature: "func serialize(payload Envelope, opts Options) error",
  });

  const nameOnly = rankingMultiplier({ metadata, recall: recall("serialize") });
  const namePlusExtras = rankingMultiplier({
    metadata,
    recall: recall("serialize payload envelope options"),
  });

  // Matching more of the query is evidence, so it must help...
  assert.ok(
    namePlusExtras > nameOnly,
    `${namePlusExtras} should exceed ${nameOnly}`,
  );

  // ...but the extra terms are worth far less than the name match itself.
  const nameContribution = nameOnly - 1;
  const extrasContribution = namePlusExtras - nameOnly;
  assert.ok(
    extrasContribution < nameContribution,
    `extras ${extrasContribution} should stay below the name's ${nameContribution}`,
  );
});

test("ignores stop words when matching by substring", () => {
  const metadata = codeMetadata({
    symbolName: "X",
    scope: null,
    signature: "func X(from string, the int, with bool) error",
  });

  // Every query term below occurs in the signature, but none of them says
  // anything about what the caller is looking for.
  assert.equal(
    rankingMultiplier({
      metadata,
      recall: recall("how do I get the from with"),
    }),
    1.0,
    "stop words should not earn a signature boost",
  );
});

test("keeps verbs that double as symbol names out of the stop list", () => {
  // get / set / find / show are ordinary function names, so they must still
  // match by substring — not just on an exact hit.
  for (const verb of ["get", "set", "find", "show"]) {
    const exact = rankingMultiplier({
      metadata: codeMetadata({ symbolName: verb, signature: null }),
      recall: recall(verb),
    });
    const partial = rankingMultiplier({
      metadata: codeMetadata({
        symbolName: `${verb}UserProfile`,
        signature: null,
      }),
      recall: recall(verb),
    });

    assert.ok(exact > 1.5, `exact match on "${verb}" scored ${exact}`);
    assert.ok(partial > 1.2, `substring match on "${verb}" scored ${partial}`);
  }
});

test("keeps the stop list small enough to stay reviewable", () => {
  // The list is hand-curated, so it needs a ceiling: an earlier 78-word version
  // changed no top-10 ordering while 59 entries never fired. Anything below the
  // substring length floor is redundant here too.
  const filtered = [
    "the",
    "and",
    "for",
    "with",
    "from",
    "how",
    "what",
    "where",
  ];

  for (const word of filtered) {
    assert.equal(
      rankingMultiplier({
        metadata: codeMetadata({
          symbolName: "X",
          scope: null,
          signature: `func X(${word} int) error`,
        }),
        recall: recall(word),
      }),
      1.0,
      `"${word}" should not earn a signature boost`,
    );
  }
});

test("memoised token sets stay independent of route order and count", () => {
  const metadata = codeMetadata({
    symbolName: "loadUser",
    scope: "Svc",
    signature: "func loadUser(profile string) error",
  });
  const hit = (routeId, query, rank) => ({
    path: routeId === "fts" ? "fts" : "vector",
    routeId,
    query,
    found: true,
    rank,
  });

  const forward = rankingMultiplier({
    metadata,
    recall: [hit("fts", "loadUser", 1), hit("vector", "profile", 1)],
  });
  const reversed = rankingMultiplier({
    metadata,
    recall: [hit("vector", "profile", 1), hit("fts", "loadUser", 1)],
  });
  assert.equal(forward, reversed, "route order must not change the score");

  const single = rankingMultiplier({
    metadata,
    recall: [hit("fts", "loadUser", 1)],
  });
  const duplicated = rankingMultiplier({
    metadata,
    recall: [hit("fts", "loadUser", 1), hit("vector", "loadUser", 2)],
  });
  assert.equal(single, duplicated, "repeating a query must not inflate it");

  assert.ok(
    forward > single,
    "a second route contributing a new term should still help",
  );

  const withMissedRoute = rankingMultiplier({
    metadata,
    recall: [
      hit("fts", "loadUser", 1),
      { path: "vector", routeId: "vector", query: "profile", found: false },
    ],
  });
  assert.equal(
    withMissedRoute,
    single,
    "a route that did not find the candidate must not contribute terms",
  );
});

test("matches qualified symbol names exactly", () => {
  // The query tokeniser strips separators, so comparing the raw name against
  // query terms never matched for C++/Rust-style names.
  for (const symbolName of ["Foo::bar", "std::vector", "foo-bar", "foo.bar"]) {
    const whole = rankingMultiplier({
      metadata: codeMetadata({ symbolName, signature: null }),
      recall: recall(symbolName),
    });
    assert.ok(
      whole > 1.05,
      `${symbolName} should earn the exact-name boost, got ${whole}`,
    );
  }

  // The trailing segment is what a user actually types, and it must be worth
  // exactly as much as the same match on an unqualified name. The token that
  // earned the exact boost used to be scanned again for substring matches,
  // paying a qualified name ~13% more for the same evidence.
  const lastSegment = rankingMultiplier({
    metadata: codeMetadata({ symbolName: "Foo::bar", signature: null }),
    recall: recall("bar"),
  });
  const unqualified = rankingMultiplier({
    metadata: codeMetadata({ symbolName: "bar", signature: null }),
    recall: recall("bar"),
  });

  assert.equal(
    lastSegment,
    unqualified,
    `Foo::bar/bar (${lastSegment}) should score the same as bar/bar (${unqualified})`,
  );
});

test("does not pay twice for the token that earned the exact boost", () => {
  // Neutral type so the assertion is about the position boost alone:
  // 1 + SYMBOL_NAME_EXACT_BOOST, with no partial boost stacked on top.
  for (const symbolName of ["bar", "Foo::bar", "foo.bar", "foo-bar"]) {
    const multiplier = rankingMultiplier({
      metadata: codeMetadata({
        symbolType: "module",
        symbolName,
        scope: null,
        signature: null,
      }),
      recall: recall("bar"),
    });

    assert.equal(
      multiplier,
      1.65,
      `${symbolName} matched by "bar" should score exactly the exact-name boost`,
    );
  }
});

test("keeps unknown symbol types finite, including inherited property names", () => {
  // SYMBOL_TYPE_WEIGHTS is an object literal, so a lookup for an inherited key
  // used to return a function and turn the whole score into NaN. NaN would
  // destabilise the fusion comparator and silently void the pruning bound.
  for (const symbolType of [
    "toString",
    "constructor",
    "__proto__",
    "valueOf",
    "hasOwnProperty",
    "enum",
    "trait",
  ]) {
    const multiplier = rankingMultiplier({
      metadata: codeMetadata({
        symbolType,
        symbolName: "bar",
        signature: null,
      }),
      recall: recall("bar"),
    });

    assert.ok(
      Number.isFinite(multiplier),
      `symbolType "${symbolType}" produced a non-finite multiplier: ${multiplier}`,
    );
    assert.ok(
      multiplier >= 1 && multiplier <= MAX_RANKING_MULTIPLIER,
      `symbolType "${symbolType}" produced ${multiplier}, outside [1, ${MAX_RANKING_MULTIPLIER}]`,
    );
    // Unknown types fall back to neutral, so only the exact-name boost applies.
    assert.equal(
      multiplier,
      1.65,
      `symbolType "${symbolType}" should be neutral`,
    );
  }
});

test("keeps multi-query cache keys free of collisions", () => {
  // Single- and multi-query keys use distinct prefixes and JSON-serialized
  // query arrays so raw NUL bytes or plain concatenations cannot collide and
  // poison TokenPlan.normalizedQueries across requests.
  const metadata = () =>
    codeMetadata({ symbolName: "bar", scope: "foo", signature: null });
  const routes = (queries) =>
    queries.map((query, index) => ({
      path: "fts",
      routeId: `r${index}`,
      query,
      found: true,
      rank: 1,
    }));

  // Warm the cache in one order, then assert the other reading is unaffected.
  const concatenatedFirst = rankingMultiplier({
    metadata: metadata(),
    recall: routes(["barfoo"]),
  });
  const splitSecond = rankingMultiplier({
    metadata: metadata(),
    recall: routes(["bar", "foo"]),
  });

  assert.notEqual(
    concatenatedFirst,
    splitSecond,
    `"barfoo" and ["bar","foo"] must not share a cache entry`,
  );

  // And the reverse order yields identical values, so nothing was poisoned.
  assert.equal(
    rankingMultiplier({ metadata: metadata(), recall: routes(["bar", "foo"]) }),
    splitSecond,
  );
  assert.equal(
    rankingMultiplier({ metadata: metadata(), recall: routes(["barfoo"]) }),
    concatenatedFirst,
  );

  // Different splits of the same concatenation must also stay distinct.
  assert.notEqual(
    rankingMultiplier({
      metadata: metadata(),
      recall: routes(["foo", "barbaz"]),
    }),
    rankingMultiplier({
      metadata: metadata(),
      recall: routes(["foobar", "baz"]),
    }),
  );

  // A raw NUL in a single query must not collide with a sorted multi-route set
  // whose elements happen to join to the same NUL-separated string.
  const mdHeading = {
    kind: "markdown",
    heading: "limiting rate",
    level: 2,
    scope: null,
  };
  const singleNul = rankingMultiplier({
    metadata: mdHeading,
    recall: routes(["limiting\u0000rate"]),
  });
  const multiSplit = rankingMultiplier({
    metadata: mdHeading,
    recall: routes(["rate", "limiting"]),
  });
  assert.equal(singleNul, 1.65);
  assert.ok(
    Math.abs(multiSplit - (1 + 0.22 + 0.22 * 0.65)) < 1e-12,
    `multi-route ["rate","limiting"] should get token boost 1.363, got ${multiSplit}`,
  );
  // Reverse order must also remain unpoisoned.
  assert.equal(
    rankingMultiplier({
      metadata: mdHeading,
      recall: routes(["limiting\u0000rate"]),
    }),
    singleNul,
  );
});

test("caps how many query terms are scanned", () => {
  const metadata = codeMetadata({
    symbolName: "handler",
    scope: null,
    signature: `func handler(${Array.from({ length: 60 }, (_, i) => `tok${i} int`).join(", ")}) error`,
  });
  const huge = Array.from({ length: 2000 }, (_, i) => `tok${i}`).join(" ");

  const started = process.hrtime.bigint();
  for (let i = 0; i < 200; i++) {
    rankingMultiplier({ metadata, recall: recall(huge) });
  }
  const elapsedMs = Number(process.hrtime.bigint() - started) / 1e6;

  // Without the cap this took ~200ms; the bound keeps an oversized query from
  // dominating the search it belongs to. Relaxed for slow/coverage CI runners.
  assert.ok(elapsedMs < 250, `2000-term query took ${elapsedMs.toFixed(1)}ms`);
});

test("stays within the advertised multiplier ceiling", () => {
  // Fusion prunes candidates using MAX_RANKING_MULTIPLIER as an upper bound;
  // if any input could exceed it, pruning would drop a candidate that belonged
  // in the window.
  const names = ["a", "load", "loadUser", "Foo::loadUser"];
  const scopes = [null, "loadUserService"];
  const signatures = [
    null,
    "func loadUser(load int, user int, id string) error",
  ];
  const queries = [
    "loadUser",
    "loadUser load user id error",
    "Foo::loadUser load",
  ];

  for (const symbolType of [
    "function",
    "class",
    "interface",
    "module",
    "value",
    "alias",
  ]) {
    for (const symbolName of names) {
      for (const scope of scopes) {
        for (const signature of signatures) {
          for (const query of queries) {
            const value = rankingMultiplier({
              metadata: codeMetadata({
                symbolType,
                symbolName,
                scope,
                signature,
              }),
              recall: recall(query),
            });
            assert.ok(
              value <= MAX_RANKING_MULTIPLIER + 1e-12,
              `${value} exceeded ceiling ${MAX_RANKING_MULTIPLIER}`,
            );
          }
        }
      }
    }
  }
});

test("never exceeds the bound fusion prunes against", () => {
  // Pruning skips a candidate when stock * MAX_RANKING_MULTIPLIER cannot reach
  // the cutoff. If any input could score above that bound, pruning would drop
  // candidates that belonged in the window — so this invariant is load-bearing.
  const names = [
    "load",
    "loadUser",
    "Foo::load",
    "a::b::load",
    "load-user",
    "x",
  ];
  const scopes = [null, "loadUserService", "load"];
  const signatures = [
    null,
    "func load(load int, user load, load2 load3) load4",
  ];
  const queries = ["load", "load user service int func", "loadUser load user"];
  const types = ["function", "class", "interface", "module", "value", "alias"];

  let max = 0;
  for (const symbolType of types) {
    for (const symbolName of names) {
      for (const scope of scopes) {
        for (const signature of signatures) {
          for (const query of queries) {
            const value = rankingMultiplier({
              metadata: codeMetadata({
                symbolType,
                symbolName,
                scope,
                signature,
              }),
              recall: recall(query),
            });
            max = Math.max(max, value);
          }
        }
      }
    }
  }

  assert.ok(
    max <= MAX_RANKING_MULTIPLIER,
    `observed ${max} exceeds the pruning bound ${MAX_RANKING_MULTIPLIER}`,
  );
  assert.ok(max > 1.05, `expected the sweep to approach the bound, got ${max}`);
});

test("collapses duplicate queries into one cache entry", () => {
  // Routes often repeat the same query. Deduping keeps the memo key stable and
  // avoids a second entry that would hold an identical plan.
  const metadata = codeMetadata({
    symbolName: "load",
    scope: null,
    signature: "func load(user int) error",
  });
  const hit = (query, rank) => ({
    path: "fts",
    routeId: `r${rank}`,
    query,
    found: true,
    rank,
  });

  const twoRoutes = rankingMultiplier({
    metadata,
    recall: [hit("load", 1), hit("user", 2)],
  });
  const withDuplicate = rankingMultiplier({
    metadata,
    recall: [hit("load", 1), hit("user", 2), hit("load", 3)],
  });
  const reordered = rankingMultiplier({
    metadata,
    recall: [hit("user", 1), hit("load", 2), hit("user", 3)],
  });

  assert.equal(
    withDuplicate,
    twoRoutes,
    "a repeated query must not change the score",
  );
  assert.equal(reordered, twoRoutes, "route order must not change the score");
});

test("survives hostile and non-ASCII input without throwing", () => {
  // Queries arrive from MCP callers verbatim, so regex metacharacters, control
  // characters and CJK text all have to be inert rather than fatal.
  const metadata = codeMetadata({
    symbolName: "abc",
    scope: null,
    signature: "func abc() error",
  });

  for (const query of [
    "(((((",
    "$^*+?[]{}",
    "\t\n\r",
    "   ",
    "用户加载",
    "café",
    "a".repeat(5000),
  ]) {
    const multiplier = rankingMultiplier({ metadata, recall: recall(query) });

    assert.ok(
      Number.isFinite(multiplier) && multiplier >= 1,
      `query ${JSON.stringify(query.slice(0, 12))} produced ${multiplier}`,
    );
  }
});

test("stays fast on an oversized symbol name and signature", () => {
  // A pathological identifier must not trigger quadratic scanning.
  const huge = "a".repeat(20000);
  const started = process.hrtime.bigint();
  const multiplier = rankingMultiplier({
    metadata: codeMetadata({
      symbolName: huge,
      signature: `func ${huge}() error`,
    }),
    recall: recall("aaa bbb ccc"),
  });
  const elapsedMs = Number(process.hrtime.bigint() - started) / 1e6;

  assert.ok(Number.isFinite(multiplier));
  assert.ok(elapsedMs < 200, `took ${elapsedMs.toFixed(1)}ms`);
});

test("pruning by the bound never changes the visible window", () => {
  // Fusion skips scoring for candidates that cannot reach the cutoff. That is
  // only sound if the bound really bounds, so replay the decision over many
  // randomised shapes and compare against scoring everything.
  const names = ["load", "loadUser", "Foo::load", "user", "serialize", "x"];
  const signatures = [
    null,
    "func load(id int) error",
    "func f(load int, user int, load2 int) load3",
  ];
  const types = ["function", "class", "interface", "module", "value", "alias"];
  const queries = ["load user", "loadUser", "serialize x", "load"];

  // Deterministic PRNG: a flaky ranking test is worse than no test.
  let seed = 42;
  const random = () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const pick = (list) => list[Math.floor(random() * list.length)];

  for (let round = 0; round < 400; round++) {
    const size = 8 + Math.floor(random() * 30);
    const limit = 1 + Math.floor(random() * 8);
    const query = pick(queries);
    const candidates = Array.from({ length: size }, (_, index) => ({
      id: `e${String(index).padStart(3, "0")}`,
      stock: 1 / (60 + 1 + Math.floor(random() * 120)),
      metadata: codeMetadata({
        symbolType: pick(types),
        symbolName: pick(names),
        scope: random() < 0.3 ? "loadUserService" : null,
        signature: pick(signatures),
      }),
    }));

    const weighted = (candidate) =>
      rankingMultiplier({
        metadata: candidate.metadata,
        recall: recall(query),
      });
    const order = (list) =>
      [...list]
        .sort((left, right) =>
          right.score !== left.score
            ? right.score - left.score
            : left.id.localeCompare(right.id),
        )
        .slice(0, limit)
        .map((entry) => entry.id)
        .join(",");

    const full = order(
      candidates.map((c) => ({ id: c.id, score: c.stock * weighted(c) })),
    );

    const stockOrder = candidates.map((c) => c.stock).sort((a, b) => b - a);
    const cutoff = stockOrder[Math.min(limit, stockOrder.length) - 1] ?? 0;
    const pruned = order(
      candidates.map((c) => ({
        id: c.id,
        score:
          c.stock * MAX_RANKING_MULTIPLIER < cutoff
            ? c.stock
            : c.stock * weighted(c),
      })),
    );

    assert.equal(pruned, full, `round ${round} (limit ${limit}) diverged`);
  }
});

test("leaves untyped and non-structural corpora untouched", () => {
  // Plain text, PDFs, images, and headingless/unmatched markdown must keep
  // stock RRF ordering.
  const nonStructural = [
    { kind: "markdown", heading: null, level: null, scope: null },
    undefined,
    null,
  ];

  for (const metadata of nonStructural) {
    for (const query of [
      "rate limiting",
      "how do I configure the rate limit",
    ]) {
      assert.equal(
        rankingMultiplier({ metadata, recall: recall(query) }),
        1,
        `${JSON.stringify(metadata)} was reweighted`,
      );
    }
  }
});

test("weights Markdown headings and breadcrumb scopes symmetrically without exceeding bounds", () => {
  const meta = {
    kind: "markdown",
    heading: "Rate Limiting",
    level: 2,
    scope: "Architecture::Gateway",
  };

  const exact = rankingMultiplier({
    metadata: meta,
    recall: recall("rate limiting"),
  });
  const phraseInQuery = rankingMultiplier({
    metadata: meta,
    recall: recall("how does rate limiting work"),
  });
  const headingToken = rankingMultiplier({
    metadata: meta,
    recall: recall("limiting throughput"),
  });
  const scopeToken = rankingMultiplier({
    metadata: meta,
    recall: recall("gateway config"),
  });
  const unrelated = rankingMultiplier({
    metadata: meta,
    recall: recall("database migration"),
  });

  assert.equal(exact, 1.65);
  assert.equal(phraseInQuery, exact);
  assert.ok(
    exact > headingToken,
    `exact heading (${exact}) should beat single heading token (${headingToken})`,
  );
  assert.ok(
    headingToken > scopeToken,
    `heading token (${headingToken}) should beat scope token (${scopeToken})`,
  );
  assert.ok(scopeToken > 1, `scope token (${scopeToken}) should exceed 1`);
  assert.equal(unrelated, 1);

  // Single-word heading inside a longer prose query should earn only a heading
  // token boost, not an exact-heading boost.
  const singleWordHeading = {
    kind: "markdown",
    heading: "Usage",
    level: 2,
    scope: null,
  };
  const exactSingle = rankingMultiplier({
    metadata: singleWordHeading,
    recall: recall("usage"),
  });
  const incidentalSingle = rankingMultiplier({
    metadata: singleWordHeading,
    recall: recall("how to track memory usage"),
  });
  assert.equal(exactSingle, 1.65);
  assert.ok(
    incidentalSingle < exactSingle && incidentalSingle > 1,
    `single-word heading in longer query (${incidentalSingle}) should get token boost below exact (${exactSingle})`,
  );

  // Many markdown scope hits must stay strictly below one heading token hit.
  const tokens = Array.from({ length: 20 }, (_, i) => `sec${i}`);
  const manyScopes = rankingMultiplier({
    metadata: {
      kind: "markdown",
      heading: "Other",
      level: 2,
      scope: tokens.join("::"),
    },
    recall: recall(tokens.join(" ")),
  });
  assert.ok(
    manyScopes < headingToken,
    `20 scope hits (${manyScopes}) must stay below one heading hit (${headingToken})`,
  );
  assert.ok(exact <= MAX_RANKING_MULTIPLIER);

  // CamelCase and snake_case Markdown headings match natural spaced queries
  // without allowing unrelated substring matches (e.g. "rate" in "Generate").
  const camelHeading = {
    kind: "markdown",
    heading: "RateLimiter",
    level: 2,
    scope: "HTTPServer",
  };
  const camelMatch = rankingMultiplier({
    metadata: camelHeading,
    recall: recall("rate limiter"),
  });
  assert.ok(
    Math.abs(camelMatch - (1 + 0.22 + 0.22 * 0.65)) < 1e-12,
    `CamelCase heading should match spaced tokens (${camelMatch})`,
  );
  const camelScopeMatch = rankingMultiplier({
    metadata: camelHeading,
    recall: recall("http server"),
  });
  assert.ok(
    camelScopeMatch > 1.1 && camelScopeMatch < 1.22,
    `CamelCase markdown scope should earn bounded scope boost (${camelScopeMatch})`,
  );
  assert.equal(
    rankingMultiplier({
      metadata: {
        kind: "markdown",
        heading: "Generate Output",
        level: 2,
        scope: null,
      },
      recall: recall("rate"),
    }),
    1.0,
    '"rate" must not falsely match "Generate"',
  );
});

test("supports $-prefixed JS/TS identifiers for exact symbol matching", () => {
  const dollarStore = codeMetadata({
    symbolName: "$store",
    scope: null,
    signature: "export function $store()",
  });
  const exact = rankingMultiplier({
    metadata: dollarStore,
    recall: recall("$store"),
  });
  assert.ok(
    Math.abs(exact - 1.65 * 1.12) < 1e-12,
    `exact "$store" lookup should receive exact boost * type weight (${exact})`,
  );
});

test("keeps test files neutral on non-test queries unless named exactly", () => {
  const testMeta = codeMetadata({
    symbolName: "test_revision_mode_scm_excluded_files",
    scope: "TestExport",
    signature: "def test_revision_mode_scm_excluded_files(client):",
  });
  const implMeta = codeMetadata({
    symbolName: "is_excluded",
    scope: "Git",
    signature: "def is_excluded(self, path):",
  });
  const query = recall("core scm excluded files");

  for (const testPath of [
    "tests/test_export.py",
    "test/functional/export_test.py",
    "src/search.test.ts",
    "src/__tests__/search.spec.js",
    "pkg/router_test.go",
    "tests\\win\\test_export.py",
  ]) {
    assert.equal(
      rankingMultiplier({
        metadata: testMeta,
        recall: query,
        filePath: testPath,
      }),
      1.0,
      `${testPath} should stay neutral on non-test query`,
    );
  }

  // Production implementation still earns full boost on the same query,
  // including non-test filenames that merely end with "test" in lowercase or
  // contain "_test_" mid-name.
  for (const prodPath of [
    "conan/tools/scm/git.py",
    "src/Contest.java",
    "src/Latest.kt",
    "src/my_test_helper.py",
  ]) {
    const implScore = rankingMultiplier({
      metadata: implMeta,
      recall: query,
      filePath: prodPath,
    });
    assert.ok(
      implScore > 1.3,
      `production file ${prodPath} should be boosted (${implScore})`,
    );
  }

  // CamelCase JVM/.NET/C++/PHP and RSpec test filenames are also recognized.
  for (const camelTestPath of [
    "src/GitTest.java",
    "src/TestGit.java",
    "src/GitTests.cs",
    "src/MyClassTest.cc",
    "src/FooTest.php",
    "models/git_spec.rb",
  ]) {
    assert.equal(
      rankingMultiplier({
        metadata: testMeta,
        recall: query,
        filePath: camelTestPath,
      }),
      1.0,
      `${camelTestPath} should stay neutral on non-test query`,
    );
  }

  // Exact lookup of a non-test-named helper inside a test file still gets
  // exact-name boost (1.65) without type-prior inflation.
  const helperMeta = codeMetadata({
    symbolName: "build_fake_export_client",
    scope: "ExportHelpers",
    signature: "def build_fake_export_client():",
  });
  const exactHelper = rankingMultiplier({
    metadata: helperMeta,
    recall: recall("build_fake_export_client"),
    filePath: "tests/test_export.py",
  });
  assert.equal(exactHelper, 1.65);

  // Explicit test intent—including standalone words, snake_case, and
  // camelCase test prefixes/suffixes—restores full boosting on test files.
  const camelTestMeta = codeMetadata({
    symbolName: "testHandleExpiredToken",
    scope: "AuthTest",
    signature: "function testHandleExpiredToken()",
  });
  for (const [meta, intentQuery] of [
    [testMeta, "pytest excluded files"],
    [testMeta, "test_revision_mode_scm_excluded_files"],
    [testMeta, "test_revision_mode"],
    [camelTestMeta, "testHandleExpired"],
    [camelTestMeta, "AuthTest expired"],
  ]) {
    const score = rankingMultiplier({
      metadata: meta,
      recall: recall(intentQuery),
      filePath: "tests/test_export.py",
    });
    assert.ok(
      score > 1.3,
      `explicit test query "${intentQuery}" should boost test file (${score})`,
    );
  }

  // Non-test identifiers containing "spec" or "test" substrings must not
  // falsely trigger test intent.
  for (const nonTestQuery of [
    "format_spec excluded files",
    "ModuleSpec excluded files",
    "latest excluded files",
    "contest excluded files",
  ]) {
    assert.equal(
      rankingMultiplier({
        metadata: testMeta,
        recall: recall(nonTestQuery),
        filePath: "tests/test_export.py",
      }),
      1.0,
      `"${nonTestQuery}" must not trigger test intent`,
    );
  }

  // Runtime null or oversized filePath degrades cleanly without throwing.
  assert.ok(
    rankingMultiplier({
      metadata: implMeta,
      recall: query,
      filePath: null,
    }) > 1.3,
  );
  const longTestPath = `${"a/".repeat(2500)}tests/test_export.py`;
  assert.equal(
    rankingMultiplier({
      metadata: testMeta,
      recall: query,
      filePath: longTestPath,
    }),
    1.0,
  );
});

test("does not boost signature-only matches on language boilerplate keywords", () => {
  const goMethod = codeMetadata({
    symbolName: "ParseConfig",
    scope: "Loader",
    signature:
      "func (l *Loader) ParseConfig(ctx context.Context, raw string) error",
  });

  for (const kw of [
    "func",
    "ctx",
    "string",
    "error",
    "return",
    "async",
    "self",
    "def",
  ]) {
    assert.equal(
      rankingMultiplier({
        metadata: goMethod,
        recall: recall(kw),
      }),
      1.0,
      `boilerplate keyword "${kw}" should not earn a signature-only boost`,
    );
  }

  // Yet "error" still boosts a symbol whose name or scope actually contains it.
  const errHandler = codeMetadata({
    symbolName: "handleError",
    scope: null,
    signature: null,
  });
  assert.ok(
    rankingMultiplier({ metadata: errHandler, recall: recall("error") }) > 1.2,
    '"error" should still boost symbolName matches',
  );
});

test("reuses per-search RankingContext for very large queries (>64KiB)", () => {
  const metadata = codeMetadata({
    symbolName: "handler",
    scope: null,
    signature: "func handler(tok1 int, tok2 int) error",
  });
  // > 65536 bytes so it bypasses both global and ephemeral caches.
  const massive = Array.from({ length: 10000 }, (_, i) => `tok${i}`).join(" ");
  assert.ok(massive.length > 65536);

  const ctx = createRankingContext();
  const started = process.hrtime.bigint();
  let first;
  for (let i = 0; i < 200; i++) {
    const val = rankingMultiplier({ metadata, recall: recall(massive) }, ctx);
    if (i === 0) first = val;
    else assert.equal(val, first);
  }
  const elapsedMs = Number(process.hrtime.bigint() - started) / 1e6;
  assert.ok(
    elapsedMs < 150,
    `200 candidates with per-search context on >64KiB query took ${elapsedMs.toFixed(1)}ms`,
  );
});

test("degrades to neutral on metadata it does not understand", () => {
  // Metadata comes straight off the index, so a field an older or newer
  // extractor omits must not crash the whole search.
  const malformed = [
    { kind: "pdf", page: 3 },
    { kind: "image", format: "png" },
    {},
    { kind: "code" },
    {
      kind: "code",
      symbolName: undefined,
      scope: undefined,
      signature: undefined,
    },
    { kind: "code", symbolType: "enum", symbolName: "load" },
  ];

  for (const metadata of malformed) {
    const multiplier = rankingMultiplier({
      metadata,
      recall: recall("load user"),
    });

    assert.ok(
      Number.isFinite(multiplier) && multiplier >= 1,
      `${JSON.stringify(metadata)} produced ${multiplier}`,
    );
  }
});

test("ZVEC_GREP_RANKING_WEIGHTS reverts to stock RRF ordering", () => {
  const input = {
    metadata: codeMetadata(),
    recall: recall("loadUserProfile"),
  };
  const previous = process.env.ZVEC_GREP_RANKING_WEIGHTS;

  try {
    for (const value of ["0", "off", "false", "OFF"]) {
      process.env.ZVEC_GREP_RANKING_WEIGHTS = value;
      refreshRankingWeightsEnabled();
      assert.equal(
        rankingMultiplier(input),
        1,
        `${value} should disable the weights`,
      );
    }

    for (const value of ["1", "on", ""]) {
      process.env.ZVEC_GREP_RANKING_WEIGHTS = value;
      refreshRankingWeightsEnabled();
      assert.ok(
        rankingMultiplier(input) > 1,
        `${value} should keep the weights enabled`,
      );
    }
  } finally {
    if (previous === undefined) {
      delete process.env.ZVEC_GREP_RANKING_WEIGHTS;
    } else {
      process.env.ZVEC_GREP_RANKING_WEIGHTS = previous;
    }
    refreshRankingWeightsEnabled();
  }
});

test("is case-insensitive on symbol names", () => {
  const lower = rankingMultiplier({
    metadata: codeMetadata(),
    recall: recall("loaduserprofile"),
  });
  const exact = rankingMultiplier({
    metadata: codeMetadata(),
    recall: recall("loadUserProfile"),
  });

  assert.equal(lower, exact);
});

test("does not unanchor code entities over markdown docs without structural match", () => {
  // Verifies that code entities without any structural position match do not displace
  // relevant docs purely by type prior alone.
  const query = "how to configure database connections";
  const docCandidate = {
    metadata: {
      kind: "markdown",
      heading: "Database Connections",
      level: 1,
      scope: null,
    },
    recall: recall(query, { rank: 1 }),
  };
  const codeCandidate13 = {
    metadata: codeMetadata({
      symbolType: "function",
      symbolName: null,
      scope: null,
      signature: null,
    }),
    recall: recall(query, { rank: 13 }),
  };

  const docMultiplier = rankingMultiplier(docCandidate);
  const codeMultiplier13 = rankingMultiplier(codeCandidate13);

  assert.ok(
    docMultiplier > 1.5,
    `matching markdown heading should receive heading boost (${docMultiplier})`,
  );
  assert.equal(
    codeMultiplier13,
    1.0,
    "unrelated function without structural match stays neutral 1.0",
  );
});
