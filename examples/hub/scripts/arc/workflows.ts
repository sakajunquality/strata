// Opt-in push consumer. The event cursor and all runs for an event commit together.
import { db, repoById, now } from "../../server/db";
import { config } from "../../server/config";
import { strata, StrataError, type StrataEvent } from "../../server/strata";

export const checkoutSha = "11bd71901bbe5b1630ceea73d27597364c9af683";
type Step = { name?: string; run: string } | { name?: string; uses: string };
export type Workflow = { name: string; job: string; steps: Step[] };
export type PushRun = { id: number; sha: string; ref: string; path: string; definition: Workflow; checkout: string; gitUrl: string };

function object(value: unknown, allowed: string[]) {
  if (!value || typeof value !== "object" || Array.isArray(value)) throw Error("Expected a mapping");
  const key = Object.keys(value).find(k => !allowed.includes(k));
  if (key) throw Error(`Unsupported workflow key: ${key}`);
  return value as Record<string, unknown>;
}

function onPush(trigger: unknown): boolean {
  if (typeof trigger === "string") return trigger === "push";
  if (Array.isArray(trigger) && trigger.every(value => typeof value === "string")) return trigger.includes("push");
  if (trigger && typeof trigger === "object" && !Array.isArray(trigger)) {
    if (!("push" in trigger)) return false;
    if (trigger.push === null) return true;
  }
  throw Error("Expected an unfiltered push trigger");
}

export function parseWorkflow(text: string, path: string, scaleSet: string): Workflow | null {
  const raw = Bun.YAML.parse(text);
  if (!raw || typeof raw !== "object" || !("on" in raw)) throw Error("Expected a workflow trigger");
  if (!onPush(raw.on)) return null;
  const doc = object(raw, ["on", "name", "jobs"]);
  if (!doc.jobs || typeof doc.jobs !== "object" || Array.isArray(doc.jobs)) throw Error("Expected jobs");
  const entries = Object.entries(doc.jobs);
  if (entries.length !== 1) throw Error("Expected one job per workflow");
  const [job, value] = entries[0]!;
  const spec = object(value, ["runs-on", "steps"]);
  if (spec["runs-on"] !== scaleSet) throw Error(`Expected runs-on: ${scaleSet}`);
  if (!Array.isArray(spec.steps) || !spec.steps.length) throw Error("Expected job steps");
  const steps = spec.steps.map((entry): Step => {
    const step = object(entry, ["name", "uses", "run"]);
    if (step.name !== undefined && typeof step.name !== "string") throw Error("Expected a step name");
    const name = step.name as string | undefined;
    if (typeof step.run === "string" && step.run.trim() && !step.run.includes("${{") && step.uses === undefined) return { name, run: step.run };
    if ((step.uses === "actions/checkout@v4" || step.uses === `actions/checkout@${checkoutSha}`) && step.run === undefined)
      return { name, uses: step.uses };
    throw Error("Expected a literal shell command or actions/checkout@v4");
  });
  return { name: typeof doc.name === "string" ? doc.name : path, job, steps };
}

export function pushSource(id: string, repository: string, scaleSet: string) {
  const registered = repoById(id);
  if (!registered || repository !== `${registered.owner_name}/${registered.name}`) throw Error("ARC repository ID does not match the Hub repository");
  const cursorKey = "arc_cursor_" + id;
  const add = db.prepare("INSERT OR IGNORE INTO arc_runs(repo_id,cursor,ref,sha,path,workflow,status,detail) VALUES(?,?,?,?,?,?,?,?)");
  async function record(event: StrataEvent) {
    const rows: [string, string, string, string | null, string, string | null][] = [];
    if (event.repo === id && event.event?.type === "push") {
      for (const update of event.event.updates ?? []) {
        if (!update.new || !update.ref.startsWith("refs/heads/")) continue;
        const dir = ".github/workflows";
        let tree;
        try { tree = await strata.tree(id, update.new, dir); }
        catch (e) {
          if (e instanceof StrataError && e.status === 404) continue;
          if (e instanceof StrataError && e.status === 400) {
            rows.push([update.ref, update.new, dir, null, "invalid", e.message]);
            continue;
          }
          throw e;
        }
        for (const file of tree.entries as { name: string; mode: string; oid: string }[]) {
          if (!file.mode.startsWith("100") || !/\.ya?ml$/i.test(file.name)) continue;
          const path = `${dir}/${file.name}`;
          const text = await (await strata.blob(id, { oid: file.oid })).text();
          try {
            const workflow = parseWorkflow(text, path, scaleSet);
            if (workflow) rows.push([update.ref, update.new, path, JSON.stringify(workflow), "queued", null]);
          } catch (e) { rows.push([update.ref, update.new, path, null, "invalid", String(e)]); }
        }
      }
    }
    db.transaction(() => {
      for (const row of rows) add.run(id, event.cursor, ...row);
      db.run("INSERT OR REPLACE INTO state(key,value) VALUES(?,?)", [cursorKey, event.cursor]);
    })();
  }
  const tick = async () => {
    try {
      const cursor = db.query<{value: string}, [string]>("SELECT value FROM state WHERE key=?").get(cursorKey);
      const { events } = await strata.events(cursor?.value ?? null);
      for (const event of events) await record(event);
    } catch (error) { console.error("ARC push consumer:", error); }
    setTimeout(tick, 1000);
  };
  void tick();
  return {
    claim(): PushRun | null {
      const checkout = "strata_job_" + crypto.randomUUID();
      const hash = new Bun.CryptoHasher("sha256").update(checkout).digest("hex");
      // An abandoned job's checkout credential also expires at the end of its lease.
      db.run("UPDATE arc_runs SET status='interrupted',checkout_hash=NULL WHERE repo_id=? AND status='running' AND expires<=?", [id, now()]);
      const row = db.query<{ id: number; sha: string; ref: string; path: string; workflow: string }, [string, number, string, string]>(`
        UPDATE arc_runs SET status='running',checkout_hash=?,expires=? WHERE id=(
          SELECT id FROM arc_runs WHERE repo_id=? AND status='queued'
          AND NOT EXISTS (SELECT 1 FROM arc_runs WHERE repo_id=? AND status='running') ORDER BY id LIMIT 1
        ) RETURNING id,sha,ref,path,workflow
      `).get(hash, now() + 900, id, id);
      return row && { ...row, definition: JSON.parse(row.workflow), checkout, gitUrl: config.strataPublicUrl };
    },
    finish(run: PushRun, status: string, detail: string) {
      db.run("UPDATE arc_runs SET status=?, detail=?,checkout_hash=NULL WHERE id=? AND status='running'", [status, detail, run.id]);
    },
  };
}
