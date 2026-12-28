// Serialized, coalesced MathJax typesetting for live preview updates.
// The server fires this after every SSE patch; patches can arrive while a
// typeset is still running, so queue one follow-up run on the latest DOM.
let chain = Promise.resolve();
let queued = false;

function mathjaxReady() {
	if (window.MathJax?.startup?.promise) return window.MathJax.startup.promise;
	return new Promise((resolve) => {
		const check = () => {
			if (window.MathJax?.startup?.promise) {
				resolve(window.MathJax.startup.promise);
			} else {
				setTimeout(check, 16);
			}
		};
		check();
	});
}

window.glyphoTypeset = function () {
	if (queued) return chain;
	queued = true;
	chain = chain
		.then(async () => {
			queued = false;
			await mathjaxReady();
			const article = document.querySelector("article#markdown");
			if (article) await window.MathJax.typesetPromise([article]);
		})
		.catch((err) => console.error("glypho: math typeset failed", err));
	return chain;
};
