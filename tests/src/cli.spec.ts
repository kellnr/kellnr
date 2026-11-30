/**
 * CLI tests for kellnr command-line interface.
 *
 * Tests:
 * - Help/usage output for various commands
 * - Version output
 * - Config show command
 * - Config init command
 * - Start command validation (missing data_dir)
 * - Start command with valid config starts server
 *
 * Note: Most tests don't require starting the server, making them fast.
 */

import fs from "fs";
import path from "path";
import os from "os";
import { spawn } from "child_process";

import { test, expect } from "@playwright/test";
import { type Options as ExecaOptions } from "execa";
import {
  exec as rawExec,
  getKellnrBinaryPath,
  assertKellnrBinaryExists,
  waitForHttpOk,
} from "./testUtils";

/**
 * Returns process.env with all KELLNR_* variables removed.
 * Ensures tests are reproducible and don't pick up user's shell config.
 */
function cleanEnv(): NodeJS.ProcessEnv {
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (key.startsWith("KELLNR_")) {
      delete env[key];
    }
  }
  return env;
}

/**
 * Wrapper around exec that uses cleanEnv by default.
 */
async function exec(cmd: string, args: string[] = [], options: ExecaOptions = {}) {
  return rawExec(cmd, args, { env: cleanEnv(), ...options });
}

test.describe("CLI Tests", () => {
  let kellnrBinary: string;
  let tempDir: string;

  test.beforeAll(() => {
    assertKellnrBinaryExists();
    kellnrBinary = getKellnrBinaryPath();
    console.log(`[setup] Using kellnr binary: ${kellnrBinary}`);
  });

  test.beforeEach(() => {
    // Create a unique temp directory for each test
    tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "kellnr-cli-test-"));
  });

  test.afterEach(() => {
    // Clean up temp directory
    if (tempDir && fs.existsSync(tempDir)) {
      fs.rmSync(tempDir, { recursive: true, force: true });
    }
  });

  test.describe("Help and Version", () => {
    test("kellnr without arguments shows usage", async () => {
      const result = await exec(kellnrBinary, []);

      expect(result.exitCode).toBe(0);
      expect(result.stdout).toContain("Usage:");
      expect(result.stdout).toContain("kellnr");
      expect(result.stdout).toContain("Commands:");
      expect(result.stdout).toContain("start");
      expect(result.stdout).toContain("config");
    });

    test("kellnr --help shows help", async () => {
      const result = await exec(kellnrBinary, ["--help"]);

      expect(result.exitCode).toBe(0);
      expect(result.stdout).toContain("Usage:");
      expect(result.stdout).toContain("Options:");
      expect(result.stdout).toContain("--config");
      expect(result.stdout).toContain("--help");
      expect(result.stdout).toContain("--version");
    });

    test("kellnr --version shows version", async () => {
      const result = await exec(kellnrBinary, ["--version"]);

      expect(result.exitCode).toBe(0);
      // Version output should contain "kellnr" and a version number
      expect(result.stdout).toMatch(/kellnr\s+\d+\.\d+\.\d+/);
    });

    test("kellnr start --help shows start options", async () => {
      const result = await exec(kellnrBinary, ["start", "--help"]);

      expect(result.exitCode).toBe(0);
      expect(result.stdout).toContain("Start the kellnr server");
      expect(result.stdout).toContain("--registry-data-dir");
      expect(result.stdout).toContain("--local-port");
      expect(result.stdout).toContain("--log-level");
    });

    test("kellnr config --help shows config subcommands", async () => {
      const result = await exec(kellnrBinary, ["config", "--help"]);

      expect(result.exitCode).toBe(0);
      expect(result.stdout).toContain("Configuration management");
      expect(result.stdout).toContain("show");
      expect(result.stdout).toContain("init");
    });
  });

  test.describe("Config Commands", () => {
    test("kellnr config show outputs valid TOML", async () => {
      const result = await exec(kellnrBinary, ["config", "show"]);

      expect(result.exitCode).toBe(0);
      // Should contain TOML sections
      expect(result.stdout).toContain("[local]");
      expect(result.stdout).toContain("[registry]");
      expect(result.stdout).toContain("[docs]");
      expect(result.stdout).toContain("[proxy]");
      expect(result.stdout).toContain("[log]");
    });

    test("kellnr config init creates default config file", async () => {
      const configPath = path.join(tempDir, "kellnr.toml");

      const result = await exec(kellnrBinary, [
        "config",
        "init",
        "-o",
        configPath,
      ]);

      expect(result.exitCode).toBe(0);
      expect(result.stdout).toContain("Configuration file created");
      expect(fs.existsSync(configPath)).toBe(true);

      // Verify file contains valid TOML config
      const content = fs.readFileSync(configPath, "utf-8");
      expect(content).toContain("[local]");
      expect(content).toContain("[registry]");
    });

    test("kellnr config init with default path creates kellnr.toml", async () => {
      // Run from temp directory so it creates kellnr.toml there
      const result = await exec(kellnrBinary, ["config", "init"], {
        cwd: tempDir,
      });

      expect(result.exitCode).toBe(0);
      expect(result.stdout).toContain("Configuration file created");

      const configPath = path.join(tempDir, "kellnr.toml");
      expect(fs.existsSync(configPath)).toBe(true);
    });

    test("kellnr config init fails if file already exists", async () => {
      const configPath = path.join(tempDir, "existing.toml");

      // Create the file first
      fs.writeFileSync(configPath, "# existing config\n");

      const result = await exec(kellnrBinary, [
        "config",
        "init",
        "-o",
        configPath,
      ]);

      expect(result.exitCode).toBe(1);
      expect(result.stderr).toContain("File already exists");
    });
  });

  test.describe("Filter Settings", () => {
    test("kellnr config show splits comma-separated filter lists from env vars", async () => {
      const result = await exec(kellnrBinary, ["config", "show"], {
        env: {
          ...cleanEnv(),
          KELLNR_CRATESIO_FILTER__LICENSE_ALLOWED: "MIT,Apache-2.0",
          KELLNR_REGISTRY_FILTER__LICENSE_EXEMPT_CRATES: "ring,openssl",
        },
      });

      expect(result.exitCode).toBe(0);
      const section = (name: string) =>
        String(result.stdout).split(`[${name}]`)[1].split("\n[")[0];
      expect(section("cratesio_filter")).toMatch(
        /license_allowed = \[\s*"MIT",\s*"Apache-2.0",\s*\]/
      );
      expect(section("registry_filter")).toMatch(
        /license_exempt_crates = \[\s*"ring",\s*"openssl",\s*\]/
      );
    });

    test("kellnr start with an invalid license from env vars fails", async () => {
      const result = await exec(kellnrBinary, ["start", "-d", tempDir], {
        env: {
          ...cleanEnv(),
          KELLNR_CRATESIO_FILTER__LICENSE_ENABLED: "true",
          KELLNR_CRATESIO_FILTER__LICENSE_ALLOWED: "MIT,MTI",
        },
      });

      // The list is split, so only the invalid entry is reported
      expect(result.exitCode).toBe(1);
      expect(result.stderr).toContain(
        'Invalid license "MTI" in cratesio_filter.license_allowed'
      );
    });

    test("kellnr start with an invalid license from CLI flags fails", async () => {
      const result = await exec(kellnrBinary, [
        "start",
        "-d",
        tempDir,
        "--registry-filter-license-enabled",
        "true",
        "--registry-filter-license-allowed",
        "Apache-2.0,MTI",
      ]);

      expect(result.exitCode).toBe(1);
      expect(result.stderr).toContain(
        'Invalid license "MTI" in registry_filter.license_allowed'
      );
    });
  });

  test.describe("Start Command Validation", () => {
    test("kellnr start without data_dir shows helpful error", async () => {
      // Create an empty config file to override any compile-time or default configs
      const emptyConfig = path.join(tempDir, "empty.toml");
      fs.writeFileSync(emptyConfig, "# Empty config - no data_dir\n");

      const result = await exec(kellnrBinary, ["-c", emptyConfig, "start"]);

      expect(result.exitCode).toBe(1);
      expect(result.stderr).toContain("No data directory configured");
      expect(result.stderr).toContain("--registry-data-dir");
      expect(result.stderr).toContain("KELLNR_REGISTRY__DATA_DIR");
    });

    test("kellnr start with -d short flag is recognized", async () => {
      // This should fail with a different error (port binding) not "unknown flag"
      // or succeed in starting. We just verify -d is a valid flag.
      const result = await exec(kellnrBinary, ["start", "-d", tempDir], {
        timeout: 5000,
      });

      // Should not complain about unknown flag
      expect(result.stderr).not.toContain("unexpected argument");
      expect(result.stderr).not.toContain("unknown");
    });

    test("kellnr start with SSO enforcement and unreachable IDP fails", async () => {
      const result = await exec(kellnrBinary, [
        "start",
        "-d",
        tempDir,
        "--oauth2-enabled",
        "true",
        "--oauth2-issuer-url",
        "http://invalid",
        "--oauth2-client-id",
        "kellnr",
        "--oauth2-client-secret",
        "secret",
        "--oauth2-enforced",
        "true",
      ]);

      expect(result.exitCode).toBe(1);
      expect(result.stdout).toContain("Failed to initialize OAuth2/OIDC handler");
      expect(result.stdout).toContain("login is impossible");
    });

    // An unparseable issuer_url is a configuration error, not an unreachable
    // provider, so Kellnr refuses to start even without SSO enforcement.
    test("kellnr start with an invalid issuer URL fails", async () => {
      const result = await exec(kellnrBinary, [
        "start",
        "-d",
        tempDir,
        "--oauth2-enabled",
        "true",
        "--oauth2-issuer-url",
        "not a url",
        "--oauth2-client-id",
        "kellnr",
        "--oauth2-client-secret",
        "secret",
      ]);

      expect(result.exitCode).toBe(1);
      expect(result.stdout).toContain("Failed to initialize OAuth2/OIDC handler");
      expect(result.stdout).toContain("Invalid issuer URL");
    });

    test("kellnr start with an enabled banner without message fails", async () => {
      const result = await exec(kellnrBinary, ["start", "-d", tempDir], {
        env: { ...cleanEnv(), KELLNR_BANNER__ENABLED: "true" },
      });

      expect(result.exitCode).toBe(1);
      expect(result.stderr).toContain(
        "banner.message is empty, but banner.enabled is true"
      );
    });
  });

  test.describe("Config File Loading", () => {
    test("kellnr config show with -c loads specified config file", async () => {
      // Create a custom config file
      const configPath = path.join(tempDir, "custom.toml");
      const customConfig = `
[local]
port = 9999

[registry]
data_dir = "/custom/path"
`;
      fs.writeFileSync(configPath, customConfig);

      const result = await exec(kellnrBinary, [
        "-c",
        configPath,
        "config",
        "show",
      ]);

      expect(result.exitCode).toBe(0);
      // Should show the custom values
      expect(result.stdout).toContain("9999");
      expect(result.stdout).toContain("/custom/path");
    });

    test("kellnr with non-existent config file shows error", async () => {
      const result = await exec(kellnrBinary, [
        "-c",
        "/nonexistent/path/kellnr.toml",
        "config",
        "show",
      ]);

      // Should exit with non-zero code
      expect(result.exitCode).not.toBe(0);
      // Should indicate config file issue
      expect(result.stderr.toLowerCase()).toMatch(/config|file|not found|error/);
    });
  });

  test.describe("Server Startup", () => {
    test("kellnr start starts server and responds to HTTP", async () => {
      // Use a unique port to avoid conflicts with other tests
      const port = 18080 + Math.floor(Math.random() * 1000);
      const dataDir = path.join(tempDir, "data");
      fs.mkdirSync(dataDir, { recursive: true });

      // Start kellnr in background (use cleanEnv() directly for spawn)
      const kellnrProcess = spawn(
        kellnrBinary,
        ["start", "-d", dataDir, "--local-port", String(port)],
        {
          stdio: ["ignore", "pipe", "pipe"],
          detached: true,
          env: cleanEnv() as NodeJS.ProcessEnv,
        }
      );

      kellnrProcess.stdout?.on("data", (data: Buffer) => {
        console.log(`[kellnr stdout] ${data.toString()}`);
      });
      kellnrProcess.stderr?.on("data", (data: Buffer) => {
        console.log(`[kellnr stderr] ${data.toString()}`);
      });

      try {
        // Wait for server to be ready
        await waitForHttpOk(`http://localhost:${port}/`, {
          timeoutMs: 30_000,
          intervalMs: 500,
        });

        // Server is up - verify it responds
        const response = await fetch(`http://localhost:${port}/`);
        expect(response.status).toBe(200);
      } finally {
        // Clean up: kill the process
        if (kellnrProcess.pid) {
          try {
            // Kill the process group (negative pid)
            process.kill(-kellnrProcess.pid, "SIGTERM");
          } catch {
            // Process may have already exited or not be a group leader
            try {
              process.kill(kellnrProcess.pid, "SIGTERM");
            } catch {
              // Ignore - process already gone
            }
          }
        }

        // Wait a bit for process to terminate
        await new Promise((resolve) => setTimeout(resolve, 1000));
      }
    });
  });
});
