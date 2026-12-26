const [requestFile, resultFile] = process.argv.slice(1);
const request = JSON.parse(fs.readFileSync(requestFile, "utf8"));
const { paint, $logger, $projectData, services } = createServices(request);
const { extensions, command, args, cli, commandLine, projectError } = request;
const outcome = {};
const report = (error) => {
	outcome.error = `${error?.message ?? error}`;
	outcome.suggestHelp = error?.suggestHelp === true;
	outcome.code = Number.isInteger(error?.errorCode) ? error.errorCode : undefined;
	if (levels.indexOf(request.logLevel) <= levels.indexOf("DEBUG")) $logger.trace(error?.stack);
};
const save = () => fs.writeFileSync(resultFile, JSON.stringify(outcome));

const hidden = (target, members) => {
	for (const [name, value] of Object.entries(members)) {
		Object.defineProperty(target, name, { value, enumerable: false, writable: true, configurable: true });
	}
	return target;
};

const failWith = (suggestHelp) => (message, ...rest) => {
	const error = new Error(format(message?.formatStr ?? message, ...rest));
	throw Object.assign(error, { suggestHelp, errorCode: message?.errorCode });
};
const $errors = {
	fail: failWith(false),
	failWithoutHelp: failWith(false),
	failWithHelp: failWith(true),
	beginCommand: (action) => action(),
};

const $options = hidden({ ...request.options }, {
	getOptionValue: (name) => $options[name],
	readGroupOption: (group, name) => $options[name],
	setupOptions() {},
	validateOptions() {},
	options: {},
});
Object.defineProperty($options, "argv", { get: () => ({ ...$options, _: [command, ...args] }), enumerable: false });
let table = {};

let calls = 0;
function write(topic, data) {
	const file = path.join(path.dirname(requestFile), `call-${++calls}`);
	fs.writeFileSync(file, JSON.stringify({ topic, table, commandLine, command, args, options: $options, ...data }));
	return file;
}
function read(file) {
	const answer = JSON.parse(fs.readFileSync(`${file}.out`, "utf8"));
	if (answer.error !== undefined) {
		throw Object.assign(new Error(answer.error), { suggestHelp: answer.suggestHelp, errorCode: answer.code });
	}
	return answer.value;
}
function ask(topic, data) {
	const file = write(topic, data);
	const { error } = spawnSync(cli, ["--serve-extension", file], { stdio: "inherit" });
	if (error) throw error;
	return read(file);
}
/** Like ask, but the other side keeps running until the returned process ends. */
async function askAndKeep(topic, data) {
	const file = write(topic, data);
	const child = spawn(cli, ["--serve-extension", file], { stdio: ["ignore", "inherit", "inherit"] });
	const stop = () => child.kill();
	process.once("exit", stop);
	child.once("exit", () => process.off("exit", stop));
	while (!fs.existsSync(`${file}.out`) && child.exitCode === null && child.signalCode === null) {
		await new Promise((resolve) => setTimeout(resolve, 50));
	}
	read(file);
	return child;
}

if ($projectData) {
	hidden($projectData, { $errors, $options });
} else {
	const missing = hidden({}, { initializeProjectData: () => $errors.fail(projectError) });
	services.projectData = missing;
	services.projectDataService.getProjectData = () => missing.initializeProjectData();
}

/** Killing an app on its splash screen can freeze the simulator. */
const splashScreen = 3000;
function deviceFrom(info) {
	const about = (action, data) => ({ action, device: info.identifier, platform: info.platform, ...data });
	const act = (action, data) => ask("device", about(action, data));
	const appOf = (app) => ({ app: app?.appId ?? app, project: app?.projectName });
	let follower;
	let startedAt = 0;
	const start = async (app) => {
		if (app?.justLaunch || $options.justlaunch) return act("start", appOf(app));
		follower?.kill();
		startedAt = Date.now();
		follower = await askAndKeep("device", about("start", { ...appOf(app), follow: true }));
	};
	const stop = async (app) => {
		const early = startedAt + splashScreen - Date.now();
		if (early > 0) await new Promise((resolve) => setTimeout(resolve, early));
		act("stop", appOf(app));
		follower?.kill();
		follower = undefined;
	};
	const applicationManager = {
		installApplication: async (packagePath, app) =>
			act("install", { package: path.resolve(packagePath), app: app ?? $projectData?.projectIdentifiers[info.platform.toLowerCase()] }),
		reinstallApplication: async (app, packagePath) => {
			if (act("apps").includes(app)) act("uninstall", { app });
			act("install", { package: path.resolve(packagePath), app });
		},
		uninstallApplication: async (app) => act("uninstall", { app }),
		startApplication: start,
		stopApplication: stop,
		restartApplication: async (app) => {
			await stop(app);
			await start(app);
		},
		getInstalledApplications: async () => act("apps"),
		isApplicationInstalled: async (app) => act("apps").includes(app),
		checkForApplicationUpdates: async () => {},
	};
	return { deviceInfo: info, isEmulator: info.type === "Emulator", applicationManager };
}
let attached = [];
let devicePlatform;
const $devicesService = {
	async initialize({ platform, deviceId, emulator, sdk, skipEmulatorStart, skipInferPlatform } = {}) {
		const found = ask("devices", {
			platform,
			device: deviceId,
			emulator: emulator === true,
			sdk,
			startEmulator: Boolean(platform) && !skipEmulatorStart,
			onePlatform: !skipInferPlatform,
		});
		devicePlatform = found.platform ?? platform;
		attached = found.devices.map(deviceFrom);
	},
	detectCurrentlyAttachedDevices: (options) => $devicesService.initialize({ skipInferPlatform: true, ...options }),
	async execute(action, accepts) {
		const results = [];
		for (const device of attached) {
			if (accepts && !accepts(device)) continue;
			results.push({ deviceIdentifier: device.deviceInfo.identifier, result: await action(device) });
		}
		return results;
	},
	getDevices: () => attached.map((device) => device.deviceInfo),
	getDeviceInstances: () => attached,
	getDevicesForPlatform: (platform) => attached.filter((d) => same(`${platform}`.toLowerCase())(d.deviceInfo.platform)),
	getDeviceByIdentifier: (id) =>
		attached.find((d) => d.deviceInfo.identifier === id) ?? $errors.fail(`Could not find device by specified identifier '${id}'.`),
	get hasDevices() {
		return attached.length > 0;
	},
	get deviceCount() {
		return attached.length;
	},
	get platform() {
		return devicePlatform;
	},
};

const runCommand = async (name, commandArguments = []) => {
	ask("command", { command: name, args: commandArguments });
	return true;
};
const choice = (message, choices) => choices[ask("prompt", { kind: "select", message, choices: choices.map((c) => c?.title ?? c?.name ?? `${c}`) })];
const aboutAnotherCopy = /^A second copy of the NativeScript CLI/;
Object.assign(services, {
	logger: { ...$logger, warn: (...parts) => aboutAnotherCopy.test(parts[0]) || $logger.warn(...parts) },
	errors: $errors,
	options: $options,
	devicesService: $devicesService,
	commandsService: {
		tryExecuteCommand: runCommand,
		executeCommandUnchecked: runCommand,
		runCommand: (reference, ...rest) => {
			if (typeof reference !== "string") $errors.fail("Only registered commands can be run by name.");
			return runCommand(reference, ...rest);
		},
		currentCommandData: { commandName: command, commandArguments: args },
		allCommands: () => [...commands.keys()],
	},
	prompter: {
		confirm: async (message, fallback) => ask("prompt", { kind: "confirm", message, fallback: fallback?.() }),
		getString: async (message, { allowEmpty, defaultAction } = {}) => {
			const text = ask("prompt", { kind: "text", message, fallback: defaultAction?.() });
			return text || allowEmpty ? text : $errors.fail(`${message} must be non-empty.`);
		},
		getPassword: async (message) => ask("prompt", { kind: "password", message }),
		promptForChoice: async (message, choices) => choice(message, choices),
		promptForDetailedChoice: async (message, choices) => {
			const chosen = choice(message, choices.map((c) => ({ ...c, title: c.title ?? c.key })));
			return chosen.value ?? chosen.title;
		},
		dispose() {},
	},
	opener: { open: (target) => ask("open", { target }) },
	settingsService: { getProfileDir: () => request.profileDir },
	userSettingsService: {
		getSettingValue: async (key) => ask("setting", { key }),
		saveSetting: async (key, value) => ask("setting", { key, value }),
		removeSetting: async (key) => ask("setting", { key, value: null }),
	},
});

const contractName = Symbol.for("nativescript:di:contractName");
const tokenName = Symbol.for("nativescript:di:injectionTokenName");
const tokenFactory = Symbol.for("nativescript:di:injectionTokenFactory");
const contextSlot = Symbol.for("nativescript:di:injectionContext");
const definitionMarker = Symbol.for("nativescript:cli:commandDefinition");
const classMarker = Symbol.for("nativescript:cli:commandClass");
const groupMarker = Symbol.for("nativescript:cli:optionsGroup");
const own = (object, key) => (Object.hasOwn(Object(object), key) ? object[key] : undefined);
const keyOf = (token) => {
	const name = typeof token === "string" ? token : own(token, contractName) ?? own(token, tokenName);
	return name === undefined ? token : bare(name);
};

let owner;
const as = (name, action) => {
	const previous = owner;
	owner = name;
	try {
		return action();
	} finally {
		owner = previous;
	}
};
const within = (injector, action) => {
	const previous = globalThis[contextSlot];
	globalThis[contextSlot] = { injector, owner: extensions };
	try {
		return action();
	} finally {
		globalThis[contextSlot] = previous;
	}
};
const isArrow = (fn) => fn.prototype === undefined;
const injected = (fn) => {
	const text = fn.toString().replace(/((\/\/.*$)|(\/\*[\s\S]*?\*\/))/gm, "");
	if (!text.startsWith("class")) return parameters(fn);
	const list = text.match(/constructor\s*\(\s*([^)]*)\)/)?.[1] ?? "";
	return list.split(",").map((name) => name.trim()).filter(Boolean);
};

const commands = new Map();
const each = (names, action) => [names].flat().forEach(action);
const load = (file) => within($injector, () => createRequire(path.join(process.cwd(), "extension.js"))(file));

class Injector {
	records = new Map();
	publicApi = { __modules__: {} };
	overrideAlreadyRequiredModule = false;

	constructor(parent, providers = []) {
		this.parent = parent;
		each(providers, (provider) => this.provide(provider));
	}
	provide(provider) {
		const {
			provide: token,
			multi,
			shared = true,
			useClass,
			useFactory,
			useExisting,
			useValue,
		} = typeof provider === "function" ? { provide: provider, useClass: provider } : provider;
		const make =
			(useClass && ((extra) => this.construct(useClass, extra))) ??
			(useFactory && (() => within(this, useFactory))) ??
			(useExisting && (() => this.get(useExisting))) ??
			(() => useValue);
		const key = keyOf(token);
		if (multi) {
			const all = this.records.get(key)?.all ?? [];
			all.push(make);
			this.records.set(key, { all, shared, make: () => all.map((one) => one()) });
		} else {
			this.records.set(key, { make, shared });
		}
	}
	find(key) {
		return this.records.get(key) ?? this.parent?.find(key);
	}
	has(token) {
		return this.find(keyOf(token)) !== undefined || (!this.parent && Object.hasOwn(services, keyOf(token)));
	}
	get(token, { optional = false } = {}) {
		return this.resolve(token, undefined, optional);
	}
	resolve(token, extra, optional = false) {
		const key = keyOf(token);
		const record = this.find(key);
		if (record?.file) {
			const { file } = record;
			record.file = undefined;
			as(record.owner, () => load(file));
			return this.resolve(token, extra, optional);
		}
		if (record?.make) {
			if (record.shared && "value" in record) return record.value;
			const value = record.make(extra);
			if (record.shared) record.value = value;
			return value;
		}
		if (typeof key === "string") {
			if (Object.hasOwn(services, key)) return services[key];
			if (key.startsWith("commands.") && commands.has(key.slice(9))) return resolveCommand(key.slice(9));
		}
		const factory = own(token, tokenFactory);
		if (factory) return within(this, factory);
		if (typeof token === "function" && typeof key !== "string") return this.construct(token, extra);
		if (optional) return null;
		throw new Error(`The extension '${owner ?? request.owner}' uses '${typeof key === "string" ? key : token}', which is not available to extensions in this version of the CLI.`);
	}
	construct(target, extra = {}) {
		return within(this, () => {
			const values = injected(target).map((name) =>
				name in extra ? extra[name] : this.resolve(name),
			);
			return isArrow(target) ? target(...values) : new target(...values);
		});
	}
	createChild(providers) {
		return new Injector(this, providers);
	}
	register(name, resolver, shared = true) {
		if (typeof name !== "string") return each(name, (provider) => this.provide(provider));
		const provider = { provide: name, shared };
		if (typeof resolver === "function") {
			provider[isArrow(resolver) && !resolver.length ? "useFactory" : "useClass"] = resolver;
		} else {
			provider.useValue = resolver;
		}
		this.provide(provider);
	}
	require(names, file) {
		each(names, (name) => this.records.set(bare(name), { file, owner }));
	}
	requirePublic(names, file) {
		this.require(names, file);
	}
	requirePublicClass(names, file) {
		this.require(names, file);
	}
	requireCommand(names, file) {
		const from = owner;
		each(names, (name) => commands.set(name, { owner: from, load: () => load(file) }));
	}
	registerCommand(names, resolver) {
		each(names, (name) => commands.set(name, { owner: commands.get(name)?.owner ?? owner, resolver }));
	}
	resolveCommand(name) {
		return resolveCommand(name);
	}
	getRegisteredCommandsNames(includeDev) {
		return [...commands.keys()].filter((name) => includeDev || !name.startsWith("dev-"));
	}
	isDefaultCommand(name) {
		return name.includes("|*");
	}
}
const $injector = new Injector();
services.injector = $injector;
services.commandRegistry = $injector;
globalThis.$injector = $injector;

const kebab = (name) => name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`);
const definitionOf = (value) => {
	if (value?.[classMarker] === true) return value.definition;
	return value?.[definitionMarker] === true ? value : undefined;
};

function commandFrom(definition) {
	const schema = Object.assign(
		{},
		...[definition.options ?? []].flat().map((part) => (part[groupMarker] ? part.schema : part)),
	);
	const fail = (message, { help = true } = {}) => $errors[help ? "failWithHelp" : "fail"]("%s", message);
	const { params } = definition;
	const specs = Array.isArray(params) ? params : [];
	let invocation;
	const begin = async (given) => {
		const context = { args: given, params: {}, options: {}, fail };
		specs.forEach(({ name, variadic }, index) => {
			if (variadic) context.params[name] = given.slice(index);
			else if (index < given.length) context.params[name] = given[index];
		});
		for (const name of Object.keys(schema)) context.options[name] = $options[name];
		context.injector = $injector.createChild([
			{ provide: "commandContext", useValue: context },
			...(definition.providers ?? []),
		]);
		invocation = { context };
		for (const check of context.injector.get("commandPreconditions", { optional: true })?.flat() ?? []) {
			await within(context.injector, () => check(context));
		}
		invocation.setup = await within(context.injector, () => definition.setup?.(context));
		return invocation;
	};
	const check = async (context) => {
		const given = context.args;
		if (!Array.isArray(params)) {
			if (params !== "any" && given.length) fail("This command doesn't accept parameters.");
		} else {
			const missing = specs.filter((spec, index) => spec.required && index >= given.length);
			if (missing.length) {
				const messages = missing.map((spec) => spec.errorMessage || `Missing required argument '${spec.name}'.`);
				fail(["You need to provide all the required parameters.", ...messages].join("\n"));
			}
			if (!specs.at(-1)?.variadic && given.length > specs.length) {
				fail(specs.length
					? `This command accepts at most ${specs.length} parameter(s), but ${given.length} were provided.`
					: "This command doesn't accept parameters.");
			}
			for (const [index, spec] of specs.entries()) {
				if (!spec.validate) continue;
				for (const value of spec.variadic ? given.slice(index) : given.slice(index, index + 1)) {
					const verdict = await within(context.injector, () => spec.validate(value, context));
					if (verdict === true) continue;
					fail(typeof verdict === "string" && verdict.trim() ? verdict : `The parameter '${value}' is not valid for '${spec.name}'.`);
				}
			}
		}
		const absent = Object.keys(schema).filter((name) => schema[name].required && context.options[name] === undefined);
		if (absent.length) fail(absent.map((name) => `The option '--${kebab(name)}' is required.`).join("\n"));
	};
	const { allowUnknownOptions } = definition;
	return {
		dashedOptions: schema,
		allowUnknownOptions,
		async canExecute(given) {
			const { context, setup } = await begin(given);
			await check(context);
			return definition.canExecute
				? within(context.injector, () => definition.canExecute(context, setup))
				: true;
		},
		async execute() {
			const { context, setup } = invocation;
			invocation.result = await within(context.injector, () => definition.run(context, setup));
		},
		async postCommandAction() {
			const { context, setup, result } = invocation;
			await within(context.injector, () => definition.postRun?.(context, result, setup));
		},
	};
}

function resolveCommand(name) {
	const entry = commands.get(name);
	if (!entry) return null;
	return as(entry.owner, () => {
		if (entry.instance) return entry.instance;
		if (entry.resolver === undefined) {
			const exported = entry.load();
			const definition = definitionOf(exported?.default ?? exported);
			if (definition) return (entry.instance = commandFrom(definition));
		}
		const { resolver } = commands.get(name);
		if (resolver === undefined) {
			throw new Error(`Command '${name}' of ${entry.owner} was not registered when its module loaded. The module must export a defineCommand() definition or register the command itself.`);
		}
		const definition = definitionOf(resolver);
		if (definition) entry.instance = commandFrom(definition);
		else entry.instance = typeof resolver === "function" ? $injector.construct(resolver) : resolver;
		return entry.instance;
	});
}

async function checkArguments(target) {
	const left = [...args];
	const allowed = target.allowedParameters ?? [];
	const mandatory = allowed.filter((p) => p.mandatory);
	if (mandatory.length > left.length) {
		const messages = mandatory.map((p) => p.errorMessage ?? "");
		$errors.failWithHelp("%s", ["You need to provide all the required parameters.", ...messages].join("\n"));
	}
	for (const param of mandatory) {
		let at = -1;
		for (const [index, value] of left.entries()) {
			if (at < 0 && (await param.validate(value))) at = index;
		}
		if (at < 0) $errors.failWithHelp("Missing mandatory parameter.");
		left.splice(at, 1);
	}
	const optional = allowed.filter((p) => !p.mandatory);
	for (const value of left) {
		if (!allowed.length) $errors.failWithHelp("This command doesn't accept parameters.");
		let at = -1;
		for (const [index, param] of optional.entries()) {
			if (at < 0 && (await param.validate(value))) at = index;
		}
		if (at < 0) $errors.failWithHelp("%s", `The parameter ${value} is not valid for this command.`);
		optional.splice(at, 1);
	}
	return true;
}

function readOptions({ dashedOptions, allowUnknownOptions }) {
	const spare = [];
	table = {};
	for (const [name, { type, default: fallback, alias }] of Object.entries(dashedOptions ?? {})) {
		const aliases = [alias ?? []].flat();
		const short = aliases.find((a) => a.length === 1);
		table[name] = { type, default: fallback, alias: short };
		for (const other of aliases.filter((a) => a !== short)) {
			table[other] = { type };
			spare.push([other, name]);
		}
	}
	const parsed = ask("options", { allowUnknownOptions: allowUnknownOptions === true });
	Object.assign($options, parsed.values);
	for (const [alias, name] of spare) {
		if (parsed.explicit.includes(alias)) $options[name] = parsed.values[alias];
	}
}

async function runCommandLine() {
	const target = resolveCommand(command);
	if (!target) throw new Error(`The extension '${request.owner}' does not provide the '${command}' command.`);
	readOptions(target);
	if (target.isDisabled) $errors.fail("This command is not applicable to your environment.");
	outcome.refused = !(await (target.canExecute ? target.canExecute(args) : checkArguments(target)));
	if (outcome.refused) return;
	await target.execute(args);
	await target.postCommandAction?.(args);
}

try {
	for (const { name, dir, modules } of extensions) {
		as(name, () => {
			if (modules) {
				for (const [key, file] of Object.entries(modules)) {
					commands.set(key, { owner: name, load: () => load(path.join(dir, file)) });
				}
				return;
			}
			try {
				load(dir);
			} catch (error) {
				if (!command) throw error;
				$logger.warn(`Error while loading ${name} is: ${error.message}`);
			}
		});
	}
	if (command) await runCommandLine();
	else outcome.commands = [...commands.keys()];
} catch (error) {
	report(error);
	save();
	process.exit(outcome.code ?? 127);
}
save();
