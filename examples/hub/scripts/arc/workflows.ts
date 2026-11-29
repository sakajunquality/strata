// Opt-in push consumer. The event cursor and all runs for an event commit together.
import { db, repoById, now } from "../../server/db";
import { config } from "../../server/config";
import { strata, StrataError, type StrataEvent } from "../../server/strata";

import { parseWorkflow, readWorkflow, type Workflow } from "./workflow-file";

export type PushRun = { id: number; sha: string; ref: string; path: string; definition: Workflow; checkout: string; gitUrl: string };

export type Claimant = { id: number; name: string; labels: string[] };

export function pushSource(id: string, repository: string, scaleSet?: string) {
  const registered = repoById(id);
  if (!registered || repository !== `${registered.owner_name}/${registered.name}`) throw Error("ARC repository ID does not match the Hub repository");
  const cursorKey = "arc_cursor_" + id;
  const add = db.prepare("INSERT OR IGNORE INTO arc_runs(repo_id,cursor,ref,sha,path,workflow,status,detail,created) VALUES(?,?,?,?,?,?,?,?,?)");
  async function record(event: StrataEvent) {
    const rows: [string, string, string, string | null, string, string | null][] = [];
    if (event.repo === id && event.event?.type === "push") {
      for (const update of event.event.updates ?? []) {
        if (!update.new || !update.ref.startsWith("refs/heads/")) continue;
        const dir = ".github/workflows";
        let tree;
        try { tree = await strata.treeAtCommit(id, update.new, dir);
          if (tree.commit !== update.new) throw Error("Strata returned a tree from a different commit"); }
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
          const text = await readWorkflow(await strata.blob(id, { oid: file.oid }));
          if (text === null) {
            rows.push([update.ref, update.new, path, null, "invalid", "Workflow exceeds 1 MiB"]);
            continue;
          }
          try {
            const workflow = parseWorkflow(text, path, scaleSet);
            if (workflow) rows.push([update.ref, update.new, path, JSON.stringify(workflow), "queued", null]);
          } catch (e) { rows.push([update.ref, update.new, path, null, "invalid", String(e)]); }
        }
      }
    }
    db.transaction(() => {
      for (const row of rows) add.run(id, event.cursor, ...row, now());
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
  return pushQueue(id, scaleSet);
}

/** The queued runs of one repository, without following its pushes. */
export function pushQueue(id: string, scaleSet?: string) {
  // An abandoned job's checkout credential also expires at the end of its lease.
  const expire = () => {
    db.run("UPDATE arc_runs SET status='interrupted',checkout_hash=NULL WHERE repo_id=? AND status='running' AND COALESCE(lease_until,expires)<=?", [id, now()]);
  };
  return {
    /** Marks the running jobs whose lease ran out as interrupted. */
    expire,
    /**
     * The oldest queued run. A scale set takes one at a time; a registered
     * runner takes the oldest whose labels it all carries, beside other runners.
     */
    claim(runner?: Claimant): PushRun | null {
      const checkout = "strata_job_" + crypto.randomUUID();
      const hash = new Bun.CryptoHasher("sha256").update(checkout).digest("hex");
      expire();
      type Row = { id: number; sha: string; ref: string; path: string; workflow: string };
      let row: Row | null;
      if (runner) {
        const carried = new Set(runner.labels.map(label => label.toLowerCase()));
        const queued = db.query<Row, [string]>("SELECT id,sha,ref,path,workflow FROM arc_runs WHERE repo_id=? AND status='queued' ORDER BY id").all(id);
        // A run queued for a scale set before labels were recorded says nothing of what it needs: it is left alone.
        const match = queued.find(run => {
          const { labels } = JSON.parse(run.workflow) as Workflow;
          return !!labels?.length && labels.every(label => carried.has(label.toLowerCase()));
        });
        row = match ? db.query<Row, [string, number, number, string, number]>(
          "UPDATE arc_runs SET status='running',checkout_hash=?,expires=?,runner_id=?,runner_name=? WHERE id=? AND status='queued' RETURNING id,sha,ref,path,workflow"
        ).get(hash, now() + 900, runner.id, runner.name, match.id) : null;
      } else {
        // Runs that registered runners were queued for may ask for other labels: those are not the scale set's.
        row = db.query<Row, [string, number, string, string | null, string]>(`
          UPDATE arc_runs SET status='running',checkout_hash=?,expires=? WHERE id=(
            SELECT id FROM arc_runs WHERE repo_id=? AND status='queued'
            AND (json_extract(workflow,'$.labels') IS NULL OR json_extract(workflow,'$.labels')=json_array(?))
            AND NOT EXISTS (SELECT 1 FROM arc_runs WHERE repo_id=? AND status='running') ORDER BY id LIMIT 1
          ) RETURNING id,sha,ref,path,workflow
        `).get(hash, now() + 900, id, scaleSet ?? null, id);
      }
      return row && { ...row, definition: JSON.parse(row.workflow), checkout, gitUrl: config.strataPublicUrl };
    },
    renew(run: PushRun, until: number) {
      return db.run("UPDATE arc_runs SET lease_until=? WHERE id=? AND status='running' AND COALESCE(lease_until,expires)>?", [until, run.id, now()]).changes === 1;
    },
    /** Whether the result was recorded: not if the lease ran out first. */
    finish(run: PushRun, status: string, detail: string) {
      // An interruption is recorded whenever the job still runs; any other result only within its lease.
      return db.run("UPDATE arc_runs SET status=?, detail=?,checkout_hash=NULL WHERE id=? AND status='running' AND (?='interrupted' OR COALESCE(lease_until,expires)>?)",
        [status, detail, run.id, status, now()]).changes === 1;
    },
  };
}
