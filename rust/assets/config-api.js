const plain = (v) => v !== null && typeof v === "object" && [Object.prototype, null].includes(Object.getPrototypeOf(v));
const defineConfig = (config) => config;
function mergeConfig(defaults, overrides) {
	if (typeof defaults === "function" || typeof overrides === "function") {
		throw new Error("mergeConfig takes config objects, not callbacks. Call the callback with the env first.");
	}
	const merged = { ...defaults };
	for (const key of Object.keys(overrides ?? {})) {
		const value = overrides[key];
		if (value === null || value === undefined) continue;
		const existing = merged[key];
		if (key === "nativeDependencies" && existing != null) {
			merged[key] = Array.isArray(existing) && Array.isArray(value)
				? [...existing, ...value]
				: (deps) => {
						const selected = typeof existing === "function" ? existing([...deps]) : existing;
						return typeof value === "function" ? value(selected) : [...selected, ...value];
					};
		} else if (Array.isArray(existing) || Array.isArray(value)) {
			merged[key] = [existing ?? [], value].flat(1);
		} else if (plain(existing) && plain(value)) {
			merged[key] = mergeConfig(existing, value);
		} else {
			merged[key] = value;
		}
	}
	return merged;
}
