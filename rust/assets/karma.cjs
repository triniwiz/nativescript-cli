process.on("message", ({ karmaConfig }) => {
  if (!karmaConfig) {
    return;
  }
  const entry = require.resolve("karma", { paths: [karmaConfig.projectDir] });
  const { Server } = require(entry);
  new Server(karmaConfig, (code) => process.exit(code)).start();
});
