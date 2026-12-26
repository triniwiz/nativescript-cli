async function runHook(request) {
	const { hook, hookName, consumesMiddlewares } = request;
	const { paint, $logger, $projectData, services } = createServices(request);
	const hookArgs = request.hookArgs;
	if (hookArgs?.projectData?.projectDir) {
		hookArgs.projectData = $projectData;
	}

	const $injector = {
		resolve(target, extra = {}) {
			if (typeof target === "function") {
				return target(...parameters(target).map((name) => lookup(name, extra)));
			}
			return lookup(target, extra);
		},
		get: (target) => $injector.resolve(target),
		require() {},
		register() {},
	};
	services.injector = $injector;

	function lookup(name, extra) {
		if (name in extra) return extra[name];
		if (bare(name) in services) return services[bare(name)];
		throw new Error(`unable to resolve ${name}`);
	}

	const middlewares = [];

	async function runDefinition(definition) {
		if (definition.name !== hookName) {
			$logger.warn(`${hook} will NOT be executed: it defines the "${definition.name}" hook but is placed at the "${hookName}" hook point.`);
			return;
		}
		const text = (message, method) =>
			typeof message === "string" && message.trim()
				? message
				: `The "${hookName}" hook called ctx.${method}() without a message.`;
		const returned = await definition.run({
			payload: hookArgs,
			wrap(middleware) {
				if (!consumesMiddlewares) {
					throw new Error(`ctx.wrap() is not available at the "${hookName}" hook point: nothing folds the middleware around a method there, so it would never run.`);
				}
				if (typeof middleware !== "function") {
					throw new Error(`ctx.wrap() expects a function at the "${hookName}" hook point.`);
				}
				middlewares.push(middleware);
			},
			fail(message) {
				throw new Error(text(message, "fail"));
			},
			skip(message) {
				throw Object.assign(new Error(text(message, "skip")), { stopExecution: false, errorAsWarning: true });
			},
		});
		if (typeof returned === "function") {
			$logger.warn(`${hook} returned a function. Returning a middleware is the legacy convention and is ignored for hook definitions — use ctx.wrap() instead.`);
		}
	}

	function runFunction(entry) {
		const extra = { hookArgs };
		const names = parameters(entry);
		const invalid = names.filter((name) => {
			try {
				lookup(name, extra);
				return false;
			} catch {
				return true;
			}
		});
		if (invalid.length) {
			$logger.warn(`${hook} will NOT be executed because it has invalid arguments - ${paint("90", invalid.join(", "))}.`);
			return;
		}
		return entry(...names.map((name) => lookup(name, extra)));
	}

	const outcome = {};
	try {
		const loaded = hook.endsWith(".mjs")
			? (await import(pathToFileURL(hook).href)).default
			: createRequire(hook)(hook);
		const entry = typeof loaded?.default === "function" ? loaded.default : loaded;
		const candidate = entry?.default ?? entry;
		if (Array.isArray(candidate)) {
			throw new Error(`${hook} exports an array, which is not a supported hook entry point. Export a single hook definition or function per file.`);
		}
		const isDefinition =
			candidate?.[Symbol.for("nativescript:cli:hookDefinition")] === true &&
			typeof candidate.run === "function";
		let running;
		if (isDefinition) {
			running = runDefinition(candidate);
		} else if (typeof entry !== "function") {
			$logger.warn(`${hook} will NOT be executed because it does not export a function.`);
		} else {
			running = runFunction(entry);
		}
		try {
			const result = await running;
			middlewares.push(...[result].flat().filter((value) => typeof value === "function"));
		} catch (error) {
			if (typeof error?.stopExecution === "boolean" && error.errorAsWarning === true) {
				$logger.warn(error.message || error);
			} else {
				$logger.error(error);
				throw error || new Error(`Failed to execute hook: ${hook}.`);
			}
		}
		if (consumesMiddlewares && middlewares.length) {
			const args = request.methodArguments ?? Object.values(hookArgs ?? {});
			let called = false;
			const original = async () => {
				called = true;
				return request.original ?? hookArgs;
			};
			const chain = middlewares.reduce(
				(previous, next) => (...forwarded) => next(forwarded.length ? forwarded : args, previous),
				original,
			);
			outcome.result = await chain();
			outcome.skipped = !called;
		}
		outcome.hookArgs = hookArgs;
	} catch (error) {
		outcome.error = `${error?.message ?? error}`;
	}
	return outcome;
}

// Hooks share this process, as they share the process of the JavaScript CLI: modules load once and keep their state.
const send = process.send.bind(process);
process.send = undefined;
const flushed = (stream) => new Promise((resolve) => stream.write("", resolve));
process.on("disconnect", () => process.exit(0));
process.on("message", async (request) => {
	const outcome = await runHook(request);
	await Promise.all([flushed(process.stdout), flushed(process.stderr)]);
	send({ outcome });
});
