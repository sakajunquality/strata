const maxWorkflowBytes = 1024 * 1024;
export const checkoutSha = "11bd71901bbe5b1630ceea73d27597364c9af683";
type Step = { name?: string; run: string } | { name?: string; uses: string };
export type Workflow = { name: string; job: string; labels?: string[]; steps: Step[] };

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

/** The labels a job asks of its runner: one name, or several that the runner must all carry. */
function runsOn(value: unknown): string[] {
  const labels = typeof value === "string" ? [value] : value;
  if (!Array.isArray(labels) || !labels.length || labels.length > 20 ||
      !labels.every(label => typeof label === "string" && /^[\w.-]{1,64}$/.test(label))) throw Error("Expected literal runs-on labels");
  return labels;
}

/** With a scale set, only that name is accepted; without one, any literal labels. */
export function parseWorkflow(text: string, path: string, scaleSet?: string): Workflow | null {
  const raw = Bun.YAML.parse(text);
  if (!raw || typeof raw !== "object" || !("on" in raw)) throw Error("Expected a workflow trigger");
  if (!onPush(raw.on)) return null;
  const doc = object(raw, ["on", "name", "jobs"]);
  if (!doc.jobs || typeof doc.jobs !== "object" || Array.isArray(doc.jobs)) throw Error("Expected jobs");
  const entries = Object.entries(doc.jobs);
  if (entries.length !== 1) throw Error("Expected one job per workflow");
  const [job, value] = entries[0]!;
  const spec = object(value, ["runs-on", "steps"]);
  if (scaleSet !== undefined && spec["runs-on"] !== scaleSet) throw Error(`Expected runs-on: ${scaleSet}`);
  const labels = runsOn(spec["runs-on"]);
  if (!Array.isArray(spec.steps) || !spec.steps.length) throw Error("Expected job steps");
  // Aliases can repeat one long command many times in a short YAML document.
  let bytes = 0;
  const steps = spec.steps.map((entry): Step => {
    const step = object(entry, ["name", "uses", "run"]);
    if (step.name !== undefined && typeof step.name !== "string") throw Error("Expected a step name");
    const name = step.name as string | undefined;
    bytes += Buffer.byteLength(JSON.stringify([name, typeof step.run === "string" ? step.run : "", typeof step.uses === "string" ? step.uses : ""]));
    if (bytes > maxWorkflowBytes) throw Error("Workflow steps exceed 1 MiB");
    if (typeof step.run === "string" && step.run.trim() && !step.run.includes("${{") && step.uses === undefined) return { name, run: step.run };
    if ((step.uses === "actions/checkout@v4" || step.uses === `actions/checkout@${checkoutSha}`) && step.run === undefined)
      return { name, uses: step.uses };
    throw Error("Expected a literal shell command or actions/checkout@v4");
  });
  return { name: typeof doc.name === "string" ? doc.name : path, job, labels, steps };
}

// A null result is a permanent input error. Transport failures still retry the event.
export async function readWorkflow(response: Response): Promise<string | null> {
  if (!response.body) return "";
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  try {
    if (Number(response.headers.get("content-length")) <= maxWorkflowBytes) {
      while (true) {
        const { done, value } = await reader.read();
        if (done) return Buffer.concat(chunks, size).toString("utf8");
        size += value.length;
        if (size > maxWorkflowBytes) break;
        chunks.push(value);
      }
    }
    await reader.cancel();
    return null;
  } finally {
    reader.releaseLock();
  }
}

/** The pinned actions/checkout archive that runners are served, refused if it is not the expected one. */
export async function checkoutArchive(path: string) {
  const archive = await Bun.file(path).arrayBuffer();
  if (new Bun.CryptoHasher("sha256").update(archive).digest("hex") !== "d208694f0c6bafcc85c43bf998637d17c10ff2a09d807325ed8f31a1d86e299d")
    throw Error("Unexpected checkout archive digest");
  return archive;
}
