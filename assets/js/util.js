/* Small helpers shared by the views. Everything runs in the browser. */

window.Magpie = window.Magpie || {};

Magpie.sleep = function (ms) {
	return new Promise(function (resolve) { setTimeout(resolve, ms); });
};

Magpie.ucfirst = function (text) {
	text = String(text || '');
	return text.charAt(0).toUpperCase() + text.slice(1);
};

/* A MediaWiki file name: spaces to underscores, first letter upper case.
   Mirrors FileName in the Rust crate for previews only; the server decides. */
Magpie.fileName = function (name) {
	name = String(name || '').trim().replace(/^(File|Image):/i, '').trim();
	return Magpie.ucfirst(name.replace(/ /g, '_'));
};

/* OAuth returns to `/`; keep the tool page and its query for then. */
Magpie.rememberRouteForLogin = function () {
	try {
		window.sessionStorage.setItem('magpie_return_to',
			window.location.pathname + window.location.search + window.location.hash);
	} catch (error) {
		/* storage unavailable */
	}
};

Magpie.commonsPage = function (name) {
	return 'https://commons.wikimedia.org/wiki/File:' + encodeURIComponent(String(name).replace(/ /g, '_'));
};

/* Replace the placeholders url2commons accepted. */
Magpie.fillDescription = function (template, values) {
	return String(template || '')
		.replace(/\$DESCRIPTOR\$/g, values.descriptor || '')
		.replace(/\$URL\$/g, values.url || '')
		.replace(/\$NL\$/g, '\n')
		.replace(/\$US\$/g, '_')
		.replace(/\[\[Category:\]\]/g, '')
		.trim();
};

Magpie.uploadedName = function (result, fallback) {
	return (result && result.res && result.res.upload && result.res.upload.filename) || fallback;
};

Magpie.statusClass = function (status) {
	if (status === 'done' || status === 'ok') return 'good';
	if (status === 'error') return 'bad';
	return 'uploading';
};

/* The reasons a MediaWiki upload was refused, in the old URL2Commons wording.
   `res.upload.warnings` is what users need; a bare "ERROR:" is not. */
Magpie.uploadFailure = function (result) {
	const res = (result && result.res) || {};
	const upload = res.upload || {};
	const warnings = upload.warnings;
	const file = (name) => String(name == null ? '' : name).replace(/^File:/, '');
	const t = Magpie.t;

	if (warnings) {
		const parts = [];
		const known = new Set();
		const take = (key) => {
			known.add(key);
			return Object.prototype.hasOwnProperty.call(warnings, key) ? warnings[key] : undefined;
		};
		let value;
		if ((value = take('duplicate')) !== undefined && value.length) {
			parts.push(t('magpie_upload_identical_exists', [file(value[0])]));
		}
		if ((value = take('exists')) !== undefined) parts.push(t('magpie_upload_other_name', [file(value)]));
		if ((value = take('exists-normalized')) !== undefined) parts.push(t('magpie_upload_equivalent_name', [file(value)]));
		if ((value = take('duplicate-archive')) !== undefined) parts.push(t('magpie_upload_deleted_before', [file(value)]));
		if ((value = take('was-deleted')) !== undefined) parts.push(t('magpie_upload_name_deleted', [file(value)]));
		if ((value = take('badfilename')) !== undefined) parts.push(t('magpie_upload_would_rename', [value]));
		if (take('emptyfile') !== undefined) parts.push(t('magpie_upload_empty'));
		const unwanted = take('filetype-unwanted-type');
		const banned = take('filetype-banned');
		if (unwanted !== undefined || banned !== undefined) parts.push(t('magpie_upload_type_not_allowed'));
		if (take('large-file') !== undefined) parts.push(t('magpie_upload_too_large'));
		if (take('was-deleted-archive') !== undefined) parts.push(t('magpie_upload_old_version_deleted'));
		Object.keys(warnings).forEach((key) => {
			if (known.has(key)) return;
			let extra = key;
			if (warnings[key] !== '' && warnings[key] !== true) extra += ': ' + JSON.stringify(warnings[key]);
			parts.push(extra);
		});
		if (parts.length) return t('magpie_upload_not_uploaded', [parts.join('; ')]);
	}

	if (res.error) {
		const info = res.error.info || res.error.code || '';
		if (info) {
			const detail = info + (res.error.code && res.error.info ? ' [' + res.error.code + ']' : '');
			return t('magpie_upload_failure_error', [detail]);
		}
	}

	const error = result && result.error;
	if (error && error !== 'OK') return t('magpie_upload_failure_error', [error]);
	return t('magpie_upload_failure_error', [t('magpie_upload_generic_failed')]);
};

/* PHP's get_request() truthiness for a checkbox or flag parameter. */
Magpie.flag = function (value) {
	if (value === null || value === undefined) return false;
	const text = String(value).trim().toLowerCase();
	return text !== '' && text !== '0' && text !== 'false';
};
