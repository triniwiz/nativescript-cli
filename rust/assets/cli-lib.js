const resolved = JSON.parse(process.env.NATIVESCRIPT_RESOLVED_CONFIG || "{}");
const at = (object, key) =>
	String(key)
		.split(/[.[\]]+/)
		.filter(Boolean)
		.reduce((value, part) => value?.[part], object);

module.exports = {
	defineConfig,
	mergeConfig,
	loadConfig: () => resolved,
	projectConfigService: {
		getValue: (key, fallback) => at(resolved, key) ?? fallback,
		readConfig: () => resolved,
	},
};
