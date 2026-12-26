import { registerHooks } from "node:module";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const { file, code, format, env, dependencies, api } = JSON.parse(readFileSync(0, "utf8"));
const configUrl = pathToFileURL(file).href;
const stubUrl = "ns-config:nativescript";
const stub = `${api}\nexport { defineConfig, mergeConfig };`;

registerHooks({
	resolve(specifier, context, next) {
		return specifier === "nativescript"
			? { url: stubUrl, format: "module", shortCircuit: true }
			: next(specifier, context);
	},
	load(url, context, next) {
		if (url === stubUrl) {
			return { format: "module", source: stub, shortCircuit: true };
		}
		if (url === configUrl) {
			return { format, source: code, shortCircuit: true };
		}
		return next(url, context);
	},
});

// The config may print; stdout carries the result.
const write = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr);

const module = await import(configUrl);
let config = module.default?.default ?? module.default ?? module;
if (typeof config === "function") {
	config = config(env);
	if (typeof config?.then === "function") {
		throw new Error(
			"The nativescript.config callback returned a promise; it must return the config synchronously.",
		);
	}
}

if (typeof config?.nativeDependencies === "function") {
	config = { ...config, nativeDependencies: config.nativeDependencies([...dependencies]) };
}

const json = JSON.stringify(config ?? null, (key, value) =>
	typeof value === "function"
		? { $function: value.name }
		: value === undefined
			? { $undefined: true }
			: value,
);
write(json, () => process.exit(0));
