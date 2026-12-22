import { spawn } from "node:child_process";

const STEPS = ["fmt:check", "lint", "typecheck", "test", "build"];

function runStep(step) {
  return new Promise((resolve) => {
    const child = spawn("pnpm", ["run", step], {
      shell: process.platform === "win32",
      stdio: ["ignore", "pipe", "pipe"],
      env: process.env,
    });
    let output = "";
    child.stdout.on("data", (chunk) => {
      output += chunk.toString();
    });
    child.stderr.on("data", (chunk) => {
      output += chunk.toString();
    });
    child.on("error", (err) => {
      resolve({ step, ok: false, code: 1, output: `${output}${err.message}\n` });
    });
    child.on("close", (code) => {
      resolve({ step, ok: code === 0, code: code ?? 1, output });
    });
  });
}

const results = await Promise.all(STEPS.map(runStep));
const failed = results.filter((r) => !r.ok);

for (const res of results) {
  if (!res.ok) {
    process.stderr.write(`\n--- apps/gui ${res.step} failed (exit ${res.code}) ---\n`);
    process.stderr.write(res.output);
  }
}

if (failed.length > 0) {
  process.exitCode = 1;
} else {
  process.stdout.write(`gui check ok: ${STEPS.join(", ")}\n`);
}
