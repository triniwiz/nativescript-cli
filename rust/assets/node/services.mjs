import { execFile, spawn, spawnSync } from "node:child_process";
import { createRequire } from "node:module";
import * as fs from "node:fs";
import * as path from "node:path";
import { pathToFileURL } from "node:url";
import { format } from "node:util";

const levels = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL", "OFF"];

function projectDataFrom(json) {
	const { $appRelative, $resourcesRelative, $buildRelative, ...data } = json;
	const resolve = (relative, dir) => path.resolve(dir ?? data.projectDir, relative);
	const methods = {
		initializeProjectData() {},
		initializeProjectDataFromContent() {},
		getAppDirectoryPath: (dir) => resolve($appRelative, dir),
		getAppDirectoryRelativePath: () => $appRelative,
		getAppResourcesDirectoryPath: (dir) => resolve($resourcesRelative, dir),
		getAppResourcesRelativeDirectoryPath: () => $resourcesRelative,
		getBuildRelativeDirectoryPath: () => $buildRelative,
		getNsConfigRelativePath: () => "nativescript.config.js",
	};
	for (const [name, value] of Object.entries(methods)) {
		Object.defineProperty(data, name, { value, enumerable: false });
	}
	Object.defineProperty(data, "projectId", {
		get: () => data.projectIdentifiers.ios,
		enumerable: false,
	});
	return data;
}

const at = (object, key) =>
	String(key).split(/[.[\]]+/).filter(Boolean).reduce((value, part) => value?.[part], object);
const writeJson = (file, data, space = "\t") => fs.writeFileSync(file, JSON.stringify(data, null, space));
const $fs = {
	...fs,
	exists: fs.existsSync,
	readText: (file, encoding = "utf8") => fs.readFileSync(file, encoding?.encoding ?? encoding),
	readFile: fs.readFileSync,
	readJson: (file) => JSON.parse(fs.readFileSync(file, "utf8")),
	writeFile(file, data) {
		fs.mkdirSync(path.dirname(file), { recursive: true });
		fs.writeFileSync(file, data ?? "");
	},
	writeJson,
	appendFile: fs.appendFileSync,
	deleteFile: (file) => fs.rmSync(file, { force: true }),
	deleteDirectory: (dir) => fs.rmSync(dir, { recursive: true, force: true }),
	deleteDirectorySafe: (dir) => fs.rmSync(dir, { recursive: true, force: true }),
	createDirectory: (dir) => fs.mkdirSync(dir, { recursive: true }),
	ensureDirectoryExists: (dir) => fs.mkdirSync(dir, { recursive: true }),
	readDirectory: fs.readdirSync,
	copyFile: (from, to) => fs.cpSync(from, to, { recursive: true }),
	getFsStats: fs.statSync,
	getLsStats: fs.lstatSync,
	isEmptyDir: (dir) => !fs.readdirSync(dir).length,
	chmod: fs.chmodSync,
	rename: fs.renameSync,
	symlink: fs.symlinkSync,
};
const fail = (message, ...args) => {
	throw new Error(format(message?.formatStr ?? message, ...args));
};
const promised = (start) =>
	new Promise((resolve, reject) => start((error, value) => (error ? reject(error) : resolve(value))));
const $childProcess = {
	exec: (command, options) =>
		promised((done) => execFile(command, { ...options, shell: true }, done)),
	execFile: (file, args) => promised((done) => execFile(file, args, done)),
	spawn,
	spawnFromEvent: (command, args, event, options, { throwError = true } = {}) =>
		new Promise((resolve, reject) => {
			const child = spawn(command, args, options);
			const output = { stdout: "", stderr: "", exitCode: 0 };
			child.stdout?.on("data", (data) => (output.stdout += data));
			child.stderr?.on("data", (data) => (output.stderr += data));
			child.on("error", reject);
			child.on(event, (code) => {
				output.exitCode = code;
				if (code && throwError) {
					reject(new Error(`Command ${command} exited with code ${code}.\n${output.stderr}`));
				} else {
					resolve(output);
				}
			});
		}),
};
const same = (name) => (value) => `${value ?? ""}`.toLowerCase() === name;
const bare = (name) => name.replace(/^\$/, "");
function parameters(fn) {
	const source = fn.toString().replace(/((\/\/.*$)|(\/\*[\s\S]*?\*\/))/gm, "");
	const list =
		source.match(/^(?:async\s+)?(?:function)?\s*\*?\s*[^(]*\(\s*([^)]*)\)/)?.[1] ??
		source.match(/^(?:async\s+)?([\w$]+)\s*=>/)?.[1] ??
		"";
	return list.split(",").map((name) => name.trim()).filter(Boolean);
}

/** What the CLI offers to the JavaScript it runs, for one request. */
function createServices(request) {
	const { projectDir, version } = request;
	const paint = (codes, text) => (request.colors ? `\x1b[${codes}m${text}\x1b[0m` : text);
	const log = (level, stream, codes) => (...args) => {
		if (levels.indexOf(level) < levels.indexOf(request.logLevel)) return;
		const text = format(...args);
		stream.write(`${codes ? paint(codes, text) : text}\n`);
	};
	const $logger = {
		getLevel: () => request.logLevel,
		trace: log("TRACE", process.stdout, "90"),
		debug: log("DEBUG", process.stdout),
		info: log("INFO", process.stdout),
		out: log("INFO", process.stdout),
		write: (...args) => process.stdout.write(format(...args)),
		printMarkdown: (...args) =>
			$logger.info(
				"%s\n",
				format(...args)
					.replace(/`([^`]+)`/g, (_, code) => paint("33", code))
					.replace(/(\*\*|__)(.+?)\1/g, (_, mark, strong) => paint("32;1", strong)),
			),
		warn: log("WARN", process.stdout, "33"),
		warnWithLabel: log("WARN", process.stdout, "33"),
		error: log("ERROR", process.stderr, "31;1"),
		fatal: log("FATAL", process.stderr, "31;1"),
		isVerbose: () => ["TRACE", "DEBUG"].includes(request.logLevel),
		prepare: (value) => JSON.stringify(value),
	};
	const $projectData = request.projectData && projectDataFrom(request.projectData);
	const getProjectData = () => $projectData;
	const services = {
		logger: $logger,
		fs: $fs,
		childProcess: $childProcess,
		projectData: $projectData,
		projectDataService: {
			getProjectData,
			getNSValue: (dir, key) => $fs.readJson(path.join(dir, "package.json")).nativescript?.[key],
		},
		projectConfigService: {
			getValue: (key, fallback) => at($projectData?.nsConfig, key) ?? fallback,
			readConfig: () => $projectData?.nsConfig,
		},
		projectHelper: { projectDir },
		errors: { fail, failWithHelp: fail, failWithoutHelp: fail },
		options: request.options,
		staticConfig: { version, CLIENT_NAME: "ns", PROJECT_FILE_NAME: "package.json" },
		hostInfo: {
			isWindows: process.platform === "win32",
			isDarwin: process.platform === "darwin",
			isLinux: process.platform === "linux",
		},
		devicePlatformsConstants: {
			iOS: "iOS",
			Android: "Android",
			visionOS: "visionOS",
			tvOS: "tvOS",
			isiOS: same("ios"),
			isAndroid: same("android"),
		},
		mobileHelper: {
			isAndroidPlatform: same("android"),
			isiOSPlatform: same("ios"),
			isApplePlatform: (value) => ["ios", "visionos", "tvos"].includes(`${value}`.toLowerCase()),
			platformNames: ["Android", "iOS", "visionOS", "tvOS"],
		},
		testExecutionService: { platform: undefined },
		packageManager: { getPackageManagerName: async () => request.packageManager },
		injector: null,
	};
	return { paint, $logger, $projectData, services };
}
