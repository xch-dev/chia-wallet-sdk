import test from "ava";

import { isDebugDialectEnabled, setDebugDialectEnabled } from "../index.js";

test("Rue debugging requires explicit opt-in", (t) => {
  const initial = isDebugDialectEnabled();
  try {
    t.is(initial, /^(true|yes|1)$/i.test(process.env.DEBUG_CLVM ?? ""));
    setDebugDialectEnabled(true);
    t.true(isDebugDialectEnabled());
    setDebugDialectEnabled(false);
    t.false(isDebugDialectEnabled());
  } finally {
    setDebugDialectEnabled(initial);
  }
});
