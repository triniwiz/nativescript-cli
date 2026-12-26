const { isMainThread } = require("node:worker_threads");
const [port, token] = (process.env.NS_IPC_ENDPOINT ?? "").split(" ");

if (isMainThread && port && !process.send) {
	delete process.env.NS_IPC_ENDPOINT;
	const socket = require("node:net").connect(Number(port), "127.0.0.1");
	socket.write(`${token}\n`);
	socket.unref();
	socket.on("error", () => {});
	socket.on("close", () => {
		process.connected = false;
		process.emit("disconnect");
	});
	process.connected = true;
	process.send = (message, ...rest) => {
		const done = rest.findLast((argument) => typeof argument === "function");
		return socket.write(`${JSON.stringify(message)}\n`, done && (() => done(null)));
	};
	process.disconnect = () => socket.end();
}
