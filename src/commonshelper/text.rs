//! Building the Commons description page from a local file page.
//!
//! This is a port of `get_upload_text()` from the PHP CommonsHelper. It keeps
//! the PHP behaviour, including its quirks, so existing transfers keep their
//! familiar output; deliberate deviations are noted inline.

use super::data::{Catalog, lower_first, upper_first};
use super::source::SourceInfo;
use regex::{NoExpand, Regex, RegexBuilder};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use wikimisc::wiki::Wiki;
use wikimisc::wiki_api;

/// The generated wikitext and what the caller still has to decide.
#[derive(Debug, Clone)]
pub struct UploadText {
    pub text: String,
    pub is_good: bool,
    pub warnings: Vec<String>,
}

/// Whether the original categories stay in the generated description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Categories {
    Keep,
    Remove,
}

/// Builds the Commons description for one file.
pub async fn build(
    http: &reqwest::Client,
    catalog: &Catalog,
    source: &SourceInfo,
    image: &str,
    language: &str,
    project: &str,
    categories: Categories,
) -> Result<UploadText, String> {
    build_with(
        catalog,
        source,
        image,
        language,
        project,
        categories,
        |titles| async move { existing_templates(http, &titles).await },
    )
    .await
}

async fn build_with<C, Fut>(
    catalog: &Catalog,
    source: &SourceInfo,
    image: &str,
    language: &str,
    project: &str,
    categories: Categories,
    existing_templates: C,
) -> Result<UploadText, String>
where
    C: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = HashSet<String>>,
{
    let image = remove_image_namespace(catalog, image);
    let language2 = interwiki_language(language, project);

    let PreparedText {
        text: source_text,
        otrs_pattern,
        otrs_data,
        otrs_orig,
    } = prepare_text(&source.text, language, &language2)?;
    let history = build_history(source, &language2);
    let author = build_author(&history, language, project, &language2);
    let History {
        original_uploader,
        first_date,
        last_date,
        log,
        ..
    } = history;
    let Author {
        text: mut author,
        links: author_links,
    } = author;
    let mut text = add_self_author(&source_text, language, &author_links);
    let source_link = format!("{{{{transferred from|{language}.{project}}}}}");
    let orig_desc_link = format!(
        "{{{{original description|{language}.{project}|{}}}}}",
        urlencoding::encode(&image)
    );
    let date = build_date(&first_date, &last_date);

    if text.contains("{{Fair use bâtiment récent") {
        return Err("Template prevents transfer to Commons!".to_string());
    }

    // Licensing.
    let mut licensing = Licensing::default();
    let templates = license_templates(catalog, source, &text);
    let templates = licensing.apply_self_template(catalog, language, &mut text, templates)?;
    licensing.collect_template_licenses(catalog, language, project, &mut text, &templates);
    licensing.check_prevent_transfer(catalog, source, &templates);
    licensing.drop_redundant_gfdl_permission(catalog);
    licensing.remove_ignored_local_templates(catalog);

    // Which of these license templates exist on Commons?
    let candidates: Vec<String> = licensing.licenses.values().cloned().collect();
    let existing = existing_templates(candidates.clone()).await;
    let licenses2 = filter_existing_licenses(candidates, &licensing.license_params, &existing);
    let license = combine_licenses(&licenses2, &mut licensing.licenses);
    let mut license = rewrite_license(
        catalog,
        language,
        project,
        &original_uploader,
        license,
        &licensing.self_params,
    );
    let mut permission = join_permission(licensing.permission);

    // Description.
    let mut description = strip_description_headings(&text);
    if categories == Categories::Remove {
        description = remove_source_categories(&description, catalog, language, &language2);
    }

    if description.starts_with("{{NowCommons") {
        description = description
            .split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.trim().to_string());
    }
    description = description.replace(
        &format!(":{language}:{language}:"),
        &format!(":{language}:"),
    );
    description = description.replace("|\n|", "\n|");

    let mut other_versions = String::new();
    let mut source = source_link;
    let mut date = date;
    if let Some(info_name) = catalog.helper.info_template_names.get(language) {
        if let Some(info) = parse_information_template(catalog, language, info_name, &description) {
            let data = &info.fields;
            description = add_original_description(
                &info.rest,
                information_field(data, "Beschreibung"),
                Some(language),
            );
            source = add_original_description(&source, information_field(data, "Quelle"), None);
            date = add_original_date(&date, information_field(data, "Datum"));
            author = format!(
                "{}.\n{author}",
                add_original_description("", information_field(data, "Urheber"), None,)
            )
            .trim()
            .to_string();
            permission =
                add_original_description(&permission, information_field(data, "Genehmigung"), None);
            other_versions = add_original_description(
                &other_versions,
                information_field(data, "Andere Versionen"),
                None,
            );
        }
    } else if language == "de" {
        // Attempt to parse German free text.
        let german = parse_german(&description, &source, &permission, &date, &author);
        description = german.description;
        source = german.source;
        permission = german.permission;
        date = german.date;
        author = german.author;
    }

    description = remove_bad_headings(catalog, &description);

    // Final fixes.
    if description.is_empty() {
        description = "''no original description''".to_string();
    }
    permission = format!("{permission}\n{}", otrs_data.join("\n"))
        .trim()
        .to_string();
    if permission.is_empty() {
        permission = "''See license section.''".to_string();
    }
    license = license.replace("{{Author}}", "").trim().to_string();
    permission = format!("{permission}\n{otrs_orig}").trim().to_string();

    // Original categories, when they are not removed.
    let orig_cats = match categories {
        Categories::Keep => original_category_links(&description, catalog, language, &language2),
        Categories::Remove => String::new(),
    };

    description = remove_confirmed_move(&description);

    let mut fin = String::from("__NOTOC__\n");
    if orig_cats.is_empty() {
        fin.push_str("\n{{subst:Unc}} <!-- Remove this line once you have added categories -->");
    } else {
        fin.push('\n');
        fin.push_str(&orig_cats);
    }

    let wrapper = format!("{{{{{language}");
    let already_wrapped = description.split('|').next() == Some(wrapper.as_str());
    if !language.is_empty() && !already_wrapped {
        description = format!("{{{{{language}|{description}}}}}");
    }

    license = otrs_pattern.replace_all(&license, "").into_owned();
    license = license.replace("$$UPLOADER$$", &author_links);

    let out = format!(
        "\n== {{{{int:filedesc}}}} ==\n{{{{Information\n|Description={description}\n|Source={source}\n|Date={date}\n\
         |Author={author}\n|Permission={permission}\n|other_versions={other_versions}\n}}}}\n\n\
         == {{{{int:license-header}}}} ==\n{license}\n\n== {{{{Original upload log}}}} ==\n{orig_desc_link}\n{log}\n{fin}"
    );
    let out = finalise_output(out, &language2, &otrs_orig);

    Ok(UploadText {
        text: out,
        is_good: licensing.is_good,
        warnings: licensing.warnings,
    })
}

/// The interwiki prefix links point to: the source wiki.
fn interwiki_language(language: &str, project: &str) -> String {
    if language.is_empty() && project == "wikisource" {
        project.to_string()
    } else if project != "wikipedia" {
        format!("{project}:{language}")
    } else {
        language.to_string()
    }
}

/// The original wikitext after link rewriting and OTRS extraction.
struct PreparedText {
    text: String,
    otrs_pattern: Regex,
    otrs_data: Vec<String>,
    otrs_orig: String,
}

fn prepare_text(
    source_text: &str,
    language: &str,
    language2: &str,
) -> Result<PreparedText, String> {
    // The original wikitext, with every link made a link on the source wiki.
    let mut text = source_text.replace("[[", &format!("[[:{language2}:"));

    // PermissionOTRS templates are carried into the permission field.
    let otrs_pattern = RegexBuilder::new(r"\{\{PermissionOTRS[^}]*\}\}")
        .case_insensitive(true)
        .build()
        .map_err(|e| e.to_string())?;
    let otrs_data: Vec<String> = otrs_pattern
        .find_iter(&text)
        .map(|m| m.as_str().to_owned())
        .collect();

    // German OTRS templates are removed from the text and appended later.
    let mut otrs_orig = String::new();
    if language == "de" {
        let pattern = Regex::new(r"\{\{OTRS[^}]+\}\}").map_err(|e| e.to_string())?;
        otrs_orig = pattern
            .find_iter(&text)
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        text = pattern.replace_all(&text, "").into_owned();
    }
    Ok(PreparedText {
        text,
        otrs_pattern,
        otrs_data,
        otrs_orig,
    })
}

/// The original upload history, rendered for the transfer log.
struct History {
    users: Vec<String>,
    original_uploader: String,
    first_date: String,
    last_date: String,
    log: String,
}

fn build_history(source: &SourceInfo, language2: &str) -> History {
    let mut users: Vec<String> = Vec::new();
    let mut rows: BTreeMap<String, String> = BTreeMap::new();
    let mut original_uploader = String::new();
    let mut first_date = String::new();
    let mut last_date = String::new();
    for revision in &source.history {
        if !users.contains(&revision.user) {
            users.push(revision.user.clone());
        }
        original_uploader = revision.user.clone();
        let user = &revision.user;
        let user_link = format!("[[:{language2}:User:{user}|{user}]]");
        let date = short_timestamp(&revision.timestamp);
        last_date = date.clone();
        if first_date.is_empty() {
            first_date = date.clone();
        }
        let comment = revision.comment.replace('\n', " ");
        let dimensions = format!(
            "{}&times;{}&times; ({} bytes)",
            revision.width, revision.height, revision.size
        );
        rows.insert(
            revision.timestamp.clone(),
            format!("| {date} || {dimensions} || {user_link} || ''<nowiki>{comment}</nowiki>''"),
        );
    }
    let log_rows: Vec<String> = rows.values().rev().cloned().collect();
    let log = format!(
        "{{| class=\"wikitable filehistory\"\n! {{{{int:filehist-datetime}}}} !! {{{{int:filehist-dimensions}}}} !! \
         {{{{int:filehist-user}}}} !! {{{{int:filehist-comment}}}}\n|-\n{}\n|}}",
        log_rows.join("\n|-\n")
    );
    History {
        users,
        original_uploader,
        first_date,
        last_date,
        log,
    }
}

struct Author {
    text: String,
    links: String,
}

fn build_author(history: &History, language: &str, project: &str, language2: &str) -> Author {
    let orig_wiki_link = format!("[https://{language}.{project}.org {language}.{project}]");
    let original_uploader = &history.original_uploader;
    let links = format!("{{{{User at project|{original_uploader}|{project}|{language}}}}}");
    let mut text = format!("{{{{Original uploader|{original_uploader}|{project}|{language}}}}}");
    if history.users.len() > 1 {
        text.push_str(".\nLater version(s) were uploaded by ");
        let later: Vec<String> = history
            .users
            .iter()
            .filter(|user| user.as_str() != original_uploader.as_str())
            .map(|user| format!("[[:{language2}:User:{user}|{user}]]"))
            .collect();
        text.push_str(&later.join(", "));
        text.push_str(&format!(" at {orig_wiki_link}."));
    }
    Author { text, links }
}

fn add_self_author(text: &str, language: &str, author_links: &str) -> String {
    let text = if language == "nl" {
        replace_ci(text, "{{self|PD-auteur", "{{self|1=PD-self")
    } else {
        text.to_string()
    };
    replace_ci(
        &text,
        "{{self|",
        &format!("{{{{Self|author={author_links}|"),
    )
}

fn build_date(first_date: &str, last_date: &str) -> String {
    let first = first_date.get(..10).unwrap_or(first_date);
    let last = last_date.get(..10).unwrap_or(last_date);
    if first_date == last_date {
        format!("{{{{Original upload date|{first}}}}}")
    } else {
        format!("{last} (first version); {first} (last version)")
    }
}

/// License, permission, and warning state collected while processing templates.
#[derive(Default)]
struct Licensing {
    is_good: bool,
    licenses: BTreeMap<String, String>,
    license_params: BTreeMap<String, String>,
    permission: BTreeMap<String, String>,
    self_params: Vec<String>,
    warnings: Vec<String>,
}

fn license_templates(catalog: &Catalog, source: &SourceInfo, text: &str) -> Vec<String> {
    let mut templates = source.templates.clone();
    let lower_text = text.to_lowercase();
    for (indicator, template) in &catalog.common.license_indicators {
        if lower_text.contains(indicator.as_str()) {
            templates.push(template.clone());
        }
    }
    templates
}

impl Licensing {
    fn apply_self_template(
        &mut self,
        catalog: &Catalog,
        language: &str,
        text: &mut String,
        templates: Vec<String>,
    ) -> Result<Vec<String>, String> {
        // The self/self2 orgy.
        let author_field = Regex::new(r"^\s*(migration|author)\s*=").map_err(|e| e.to_string())?;
        let mut templates = templates;
        if let Some(found) =
            extract_template(text, "self").or_else(|| extract_template(text, "self2"))
        {
            for value in &found.fields {
                let mut value = value.clone();
                let commons_name = catalog.commons_template(language, &value);
                if commons_name != upper_first(&value) && !commons_name.contains('|') {
                    value = commons_name;
                }
                if !author_field.is_match(&value) {
                    value = upper_first(&value);
                }
                self.self_params.push(value);
            }
            *text = format!("{}{}", found.before, found.after);
            let mut keep = Vec::new();
            for template in templates {
                if catalog.helper.deprecated_licenses.contains(&template) {
                    keep.push(template);
                } else if self.self_params.contains(&template)
                    || template == "Self"
                    || template == "Self2"
                {
                    if let Some(permission_text) = catalog.helper.permission_texts.get(&template) {
                        self.is_good = true;
                        self.permission
                            .insert(permission_text.clone(), permission_text.clone());
                    } else if is_good_template(catalog, &template) {
                        let upper = template.to_uppercase();
                        self.permission.insert(upper.clone(), upper);
                        self.is_good = true;
                    }
                } else {
                    keep.push(template);
                }
            }
            templates = keep;
        }
        Ok(templates)
    }

    fn collect_template_licenses(
        &mut self,
        catalog: &Catalog,
        language: &str,
        project: &str,
        text: &mut String,
        templates: &[String],
    ) {
        for original in templates {
            let template =
                fix_self_template(catalog, &catalog.commons_template(language, original), text);
            if catalog.helper.info_templates.contains(&template)
                || catalog
                    .helper
                    .info_template_names
                    .values()
                    .any(|name| name == &template)
            {
                continue;
            }
            let title = format!("Template:{}", upper_first(&template));

            // The parameters as they stood in the original text.
            let pattern = ["\\{\\{", &template_pattern(original), "\\|([^\\}]*)\\}\\}"].concat();
            let params = Regex::new(&pattern)
                .ok()
                .and_then(|regex| regex.captures(text.as_str()))
                .and_then(|captures| captures.get(1))
                .map_or_else(String::new, |m| m.as_str().to_string());
            self.license_params.insert(title.clone(), params.clone());

            if title.contains('|') {
                let (name, rest) = title.split_once('|').unwrap_or((&title, ""));
                let stitched = format!("{rest}|{params}");
                self.license_params
                    .insert(name.to_string(), stitched.clone());
                self.license_params.insert(title.clone(), stitched);
                self.licenses.insert(name.to_string(), name.to_string());
            } else {
                self.licenses.insert(title.clone(), title.clone());
            }

            // Remove every occurrence of the local template from the text.
            let pattern = ["\\{\\{", &template_pattern(original), "[^\\}]*\\}\\}"].concat();
            if let Ok(regex) = RegexBuilder::new(&pattern).case_insensitive(true).build() {
                let replaced = regex.replace_all(text.as_str(), "").into_owned();
                *text = replaced;
            }

            let upper = template.to_uppercase();
            if catalog
                .helper
                .deprecated_licenses
                .contains(&upper_first(&template))
                && project == "wikipedia"
            {
                // Deprecated on Wikipedia; do not count it as a free license.
            } else if let Some(permission_text) =
                catalog.helper.permission_texts.get(&upper_first(&template))
            {
                self.permission
                    .insert(permission_text.clone(), permission_text.clone());
                self.is_good = true;
            } else if is_good_template(catalog, &template) {
                self.permission.insert(upper.clone(), upper);
                self.is_good = true;
            }
        }
    }

    fn check_prevent_transfer(
        &mut self,
        catalog: &Catalog,
        source: &SourceInfo,
        templates: &[String],
    ) {
        // Categories and templates that forbid a transfer.
        for category in &source.categories {
            for prevent in &catalog.helper.prevent_transfer_categories {
                if category.starts_with(prevent) {
                    self.is_good = false;
                    self.warnings.push(format!(
                        "Presence of category \"{category}\" prevents transfer to Commons!"
                    ));
                    break;
                }
            }
        }
        for template in templates {
            for prevent in &catalog.helper.prevent_transfer_templates {
                if template.starts_with(prevent) {
                    self.is_good = false;
                    self.warnings.push(format!(
                        "Presence of template \"{template}\" prevents transfer to Commons!"
                    ));
                    break;
                }
            }
        }
    }

    fn drop_redundant_gfdl_permission(&mut self, catalog: &Catalog) {
        if let Some(gfdl12) = catalog.helper.permission_texts.get("GFDL 1.2")
            && self.permission.contains_key(gfdl12)
            && let Some(gfdl) = catalog.helper.permission_texts.get("GFDL")
        {
            self.permission.remove(gfdl);
        }
    }

    fn remove_ignored_local_templates(&mut self, catalog: &Catalog) {
        // Templates that only exist locally.
        for ignored in &catalog.helper.ignore_local_templates {
            let local = format!("Template:{}", upper_first(ignored));
            self.licenses.retain(|_, value| value != &local);
            self.permission.remove(&ignored.to_uppercase());
        }
    }
}

fn filter_existing_licenses(
    candidates: Vec<String>,
    license_params: &BTreeMap<String, String>,
    existing: &HashSet<String>,
) -> Vec<String> {
    candidates
        .into_iter()
        .filter(|title| existing.contains(&normalise_title(title)))
        .map(
            |title| match license_params.get(&title).filter(|p| !p.is_empty()) {
                Some(params) => {
                    let params = params.trim_end_matches('|');
                    format!("{title}|{params}")
                }
                None => title,
            },
        )
        .collect()
}

fn combine_licenses(licenses2: &[String], licenses: &mut BTreeMap<String, String>) -> String {
    // Stitch the licenses back together, and drop the parameters of the
    // self templates from the license list.
    let mut combined: BTreeMap<String, String> = BTreeMap::new();
    let mut self_subs: Vec<String> = Vec::new();
    for license in licenses2 {
        let base = license.split('|').next().unwrap_or(license).to_string();
        licenses.remove(&base);
        let name = license
            .split_once(':')
            .map_or(license.as_str(), |(_, rest)| rest);
        let lower = name.to_lowercase();
        combined.insert(lower.clone(), format!("{{{{{name}}}}}"));
        if lower.starts_with("self|") || lower.starts_with("self2|") {
            let parts: Vec<&str> = name.split('|').collect();
            self_subs.push("lang".to_string());
            if lower.starts_with("self2|") {
                self_subs.push("self".to_string());
            }
            for value in parts.iter().skip(1) {
                self_subs.push(value.to_lowercase());
                self_subs.push(value.split('-').next().unwrap_or(value).to_lowercase());
            }
        }
    }
    if combined.contains_key("cc-by-sa-any") {
        combined.retain(|key, _| !key.starts_with("cc-by-sa") || key == "cc-by-sa-any");
    }
    for sub in &self_subs {
        combined.remove(sub);
    }
    combined.retain(|key, _| key != "self" && key != "self2");

    let mut license = combined.values().cloned().collect::<Vec<_>>().join("\n");
    if !licenses.is_empty() {
        let missing: Vec<&str> = licenses.values().map(String::as_str).collect();
        license.push_str(&format!(
            "\n<!-- Templates \"{}\" were used in the original description page as well , but do not appear to exist on commons. -->",
            missing.join("\", \"")
        ));
    }
    license
}

fn rewrite_license(
    catalog: &Catalog,
    language: &str,
    project: &str,
    original_uploader: &str,
    mut license: String,
    self_params: &[String],
) -> String {
    // Language-specific self templates.
    if language == "en" {
        license = license.replace(
            "{{GFDL-self}}",
            &format!("{{{{GFDL-user-en-no-disclaimers|{original_uploader}}}}}"),
        );
    }
    if language == "sr" {
        license = license.replace(
            "{{GFDL-self}}",
            &format!("{{{{GFDL-user-w|sr|Wikipedia|{original_uploader}}}}}"),
        );
    } else {
        license = license.replace(
            "{{GFDL-self}}",
            &format!("{{{{GFDL-user-{language}|{original_uploader}}}}}"),
        );
    }
    license = replace_regex(
        &license,
        r"\{\{PD-self(\|date=[\w\s]+)?\}\}",
        &format!("{{{{PD-user-w|{language}|{project}|{original_uploader}}}}}"),
    );
    for needle in [
        "{{GFDL-with-disclaimers}}",
        "{{GFDL-en}}",
        "{{GFDL-it}}",
        "{{GFDL 1.2}}",
        "{{GFDL-1.2-en}}",
    ] {
        if contains_ci(&license, needle) {
            license = license.replace("{{GFDL}}", "").trim().to_string();
        }
    }
    if contains_ci(&license, "{{GFDL-Utente}}") {
        license = license.trim().replace(
            "{{GFDL-Utente}}",
            &format!("{{{{GFDL-user-it|{original_uploader}}}}}"),
        );
    }
    if contains_ci(&license, "{{GFDL-user-en-no-disclaimers}}") {
        license = license
            .replace("{{GFDL-self-no-disclaimers}}", "")
            .trim()
            .to_string();
    }
    if contains_ci(&license, "{{GFDL-user-en-with-disclaimers}}") {
        license = license.replace("{{GFDL-self-en}}", "").trim().to_string();
    }
    license = license.replace(
        "-disclaimers}}",
        &(format!("-disclaimers|{original_uploader}") + "}}"),
    );

    if !self_params.is_empty() {
        license.push_str(&format!("\n{{{{self|{}}}}}", self_params.join("|")));
    }

    // Pseudo-duplicate licenses such as GFDL and GFDL-self.
    for (keep, drop) in &catalog.helper.license_dupes {
        if !contains_ci(&license, &format!("{{{{{keep}")) {
            continue;
        }
        license = license
            .replace(&format!("{{{{{drop}}}}}"), "")
            .trim()
            .to_string();
        license = license.replace("\n\n", "\n").trim().to_string();
    }
    license
}

fn join_permission(permission: BTreeMap<String, String>) -> String {
    let mut permission = permission.into_values().collect::<Vec<_>>().join("; ");
    if !permission.is_empty() {
        permission.push('.');
    }
    permission
}

fn strip_description_headings(text: &str) -> String {
    let mut description = text.trim().to_string();
    loop {
        let before = description.clone();
        if description.starts_with('=') {
            description = description
                .split_once('\n')
                .map_or(String::new(), |(_, rest)| rest.trim().to_string());
            continue;
        }
        let mut lines: Vec<&str> = description.split('\n').collect();
        match lines.pop() {
            Some(last) if !last.starts_with('=') => lines.push(last),
            _ => {}
        }
        description = lines.join("\n").trim().to_string();
        if description == before {
            break;
        }
    }
    if description.starts_with('*') || description.starts_with('#') {
        description.insert(0, '\n');
    }
    description
}

fn remove_source_categories(
    description: &str,
    catalog: &Catalog,
    language: &str,
    language2: &str,
) -> String {
    let mut description = description.to_string();
    for key in [language, "en"] {
        if let Some(category) = catalog.helper.category_names.get(key) {
            description = remove_category_links(&description, language2, category);
        }
    }
    description.trim().to_string()
}

fn original_category_links(
    description: &str,
    catalog: &Catalog,
    language: &str,
    language2: &str,
) -> String {
    let mut links = String::new();
    for key in [language, "en"] {
        if let Some(category) = catalog.helper.category_names.get(key) {
            links.push_str(&category_links(description, language2, category));
        }
    }
    links
}

struct InformationTemplate {
    rest: String,
    fields: BTreeMap<String, String>,
}

fn information_field<'a>(data: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    data.get(key).map_or("", String::as_str)
}

fn flush_information_field(
    catalog: &Catalog,
    data: &mut BTreeMap<String, String>,
    key: &mut String,
    value: &str,
) {
    map_information_key(catalog, key);
    if !key.is_empty() && !value.is_empty() {
        data.insert(key.clone(), value.to_string());
    }
}

fn parse_information_template(
    catalog: &Catalog,
    language: &str,
    info_name: &str,
    description: &str,
) -> Option<InformationTemplate> {
    let info = format!("{{{{{info_name}");
    let info_pattern = RegexBuilder::new(&regex::escape(&info))
        .case_insensitive(true)
        .build()
        .ok()?;
    let found = info_pattern.find(description)?;
    let d2 = format!("{info}{}", &description[found.end()..]);
    let d2 = d2.replace("|\n", "\n|").replace("\n\n", "\n");
    let mut rest_lines: Vec<String> = Vec::new();
    let mut mode_in = true;
    let mut key = String::new();
    let mut cat = String::new();
    let mut data: BTreeMap<String, String> = [
        "Beschreibung",
        "Quelle",
        "Urheber",
        "Datum",
        "Genehmigung",
        "Andere Versionen",
    ]
    .into_iter()
    .map(|k| (k.to_string(), String::new()))
    .collect();
    for line in d2.split('\n') {
        if !mode_in {
            rest_lines.push(line.to_string());
            continue;
        }
        let line = line.trim();
        if line == "}}" {
            flush_information_field(catalog, &mut data, &mut key, &cat);
            mode_in = false;
            continue;
        }
        if !line.starts_with('|') {
            cat.push('\n');
            cat.push_str(line);
            continue;
        }
        flush_information_field(catalog, &mut data, &mut key, &cat);
        let (k, v) = line.split_once('=').unwrap_or((line, ""));
        key = k.trim_start_matches('|').trim().to_string();
        cat = v.trim().to_string();
    }
    if !cat.is_empty() {
        data.insert(key.clone(), cat);
    }
    fix_localized_info_table(language, &mut data);
    Some(InformationTemplate {
        rest: rest_lines.join("\n"),
        fields: data,
    })
}

fn remove_bad_headings(catalog: &Catalog, description: &str) -> String {
    let mut kept = Vec::new();
    for line in description.split('\n') {
        let heading = line.replace('=', "").trim().to_lowercase();
        if catalog.helper.bad_headings.contains(&heading) {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_string()
}

fn remove_confirmed_move(description: &str) -> String {
    if let Some(found) = RegexBuilder::new(&regex::escape("{{Nach Commons verschieben (bestätigt)"))
        .case_insensitive(true)
        .build()
        .ok()
        .and_then(|regex| regex.find(description))
    {
        let after = &description[found.end()..];
        if let Some((_, rest)) = after.split_once("}}") {
            return format!("{}{}", &description[..found.start()], rest)
                .trim()
                .to_string();
        }
    }
    description.to_string()
}

fn finalise_output(mut out: String, language2: &str, otrs_orig: &str) -> String {
    // Remove categories Commons does not want.
    for category in ["Hidden categories", "Stub icons"] {
        out = replace_ci(&out, &format!("[[Category:{category}]]"), "");
        out = replace_ci(
            &out,
            &format!("[[Category:{}]]", category.replace(' ', "_")),
            "",
        );
    }
    out = replace_ci(&out, "{{PD}}", "");
    out = out.replace("|Migration=relicense", "|migration=relicense");
    out = replace_regex(
        &out,
        &format!(r"\[\[(:{}:[^|\]]+)\]\]", regex::escape(language2)),
        "[[$1|]]",
    );
    out = replace_ci(&out, "[[:wikiversity:beta:", "[[:betawikiversity:");
    if !otrs_orig.is_empty() {
        out = out.replace("{{OTRS}}", "");
    }
    out = out.replace("Http://", "http://");
    out = out.replace('\t', "");
    out
}

fn short_timestamp(timestamp: &str) -> String {
    let mut parts: Vec<&str> = timestamp.split(':').collect();
    parts.pop();
    parts
        .join(":")
        .replace('T', " ")
        .replace('z', "")
        .trim()
        .to_string()
}

fn remove_image_namespace(catalog: &Catalog, image: &str) -> String {
    let lower = image.to_lowercase();
    // `File:` is not in the PHP alias list, but accepting it prevents a
    // duplicated namespace ("File:File:…") when users paste a full title.
    let has_alias = lower.starts_with("file:")
        || catalog
            .common
            .image_aliases
            .iter()
            .any(|alias| lower.starts_with(alias));
    if has_alias {
        return image
            .split_once(':')
            .map_or_else(|| image.to_string(), |(_, rest)| rest.to_string());
    }
    image.to_string()
}

fn is_good_template(catalog: &Catalog, template: &str) -> bool {
    let lower = template.to_lowercase();
    catalog.common.good_templates.contains(&lower)
        || lower.starts_with("cc")
        || lower.starts_with("pd")
}

fn fix_self_template(catalog: &Catalog, template: &str, text: &str) -> String {
    let lower = template.to_lowercase();
    if !matches!(lower.as_str(), "pd" | "gfdl") {
        return template.to_string();
    }
    let text = text.to_lowercase().replace(' ', "");
    if catalog
        .helper
        .self_texts
        .iter()
        .any(|needle| text.contains(needle))
    {
        format!("{template}-self")
    } else {
        template.to_string()
    }
}

fn map_information_key(catalog: &Catalog, key: &mut String) {
    let lower = key.to_lowercase();
    if let Some(mapped) = catalog.helper.information_keys.get(&lower) {
        *key = upper_first(mapped);
    }
}

fn fix_localized_info_table(language: &str, data: &mut BTreeMap<String, String>) {
    if language != "fi" {
        return;
    }
    let mapping = [
        ("Kuvaus", "Beschreibung"),
        ("Lähde", "Quelle"),
        ("Päiväys", "Datum"),
        ("Tekijänoikeuksien haltija", "Urheber"),
    ];
    for (from, to) in mapping {
        if data.get(to).is_some_and(|value| !value.is_empty()) {
            continue;
        }
        if let Some(value) = data.get(&upper_first(from)).cloned() {
            data.insert(to.to_string(), value);
        }
        if let Some(value) = data.get(&lower_first(from)).cloned() {
            data.insert(to.to_string(), value);
        }
    }
}

fn add_original_description(desc: &str, orig: &str, language: Option<&str>) -> String {
    let orig = orig.trim();
    if orig.is_empty() {
        return desc.to_string();
    }
    let desc = desc.trim();
    if desc.is_empty() {
        return orig.to_string();
    }
    match language {
        Some(language) => format!("{{{{{language}|{orig}<br/>\n{desc}}}}}"),
        None => format!("{desc}<br/>\n(Original text : ''{orig}'')"),
    }
}

fn add_original_date(desc: &str, orig: &str) -> String {
    let orig = orig.trim();
    if orig.is_empty() {
        return desc.to_string();
    }
    let desc = desc.trim();
    if desc.is_empty() {
        return orig.to_string();
    }
    format!("{orig}<br/>\n({desc})")
}

fn add_br(first: &str, second: &str) -> String {
    match (first.trim(), second.trim()) {
        ("", second) => second.to_string(),
        (first, "") => first.to_string(),
        (first, second) => format!("{first}<br/>\n{second}"),
    }
}

struct GermanFreeText {
    description: String,
    source: String,
    permission: String,
    date: String,
    author: String,
}

fn parse_german(
    description: &str,
    source: &str,
    permission: &str,
    date: &str,
    author: &str,
) -> GermanFreeText {
    let beginnings = ['*', '\'', ' '];
    let continuations = ['\'', ':', ' '];
    let mut description_out = String::new();
    let mut source = source.to_string();
    let mut permission = permission.to_string();
    let mut date = date.to_string();
    let mut author = author.to_string();

    for original in description.split('\n') {
        let mut line = original;
        let mut key = String::new();
        while line.starts_with(|c| beginnings.contains(&c)) {
            line = &line[1..];
        }
        while let Some(c) = line.chars().next() {
            if c.is_ascii_alphabetic() || c == '/' {
                key.push(c);
                line = &line[c.len_utf8()..];
            } else {
                break;
            }
        }
        while line.starts_with(|c| continuations.contains(&c)) {
            line = &line[1..];
        }
        let key = key.to_uppercase();
        let line = upper_first(line.trim());
        match key.as_str() {
            "QUELLE" => source = add_original_description(&source, &line, None),
            "LIZENZSTATUS" | "LIZENZ" => {
                permission = add_original_description(&permission, &line, None)
            }
            "DATUM" => date = add_br(&line, &date),
            "FOTOGRAF" | "ZEICHNER" | "FOTOGRAF/ZEICHNER" => author = add_br(&line, &author),
            "BESCHREIBUNG" | "BILDBESCHREIBUNG" => {
                description_out = format!(
                    "{}\n",
                    add_original_description(&description_out, &line, None)
                );
            }
            _ => {
                description_out.push_str(original);
                description_out.push('\n');
            }
        }
    }
    GermanFreeText {
        description: description_out.trim().to_string(),
        source,
        permission,
        date,
        author,
    }
}

fn category_regex(language2: &str, category: &str) -> Option<Regex> {
    let pattern = format!(r"\[\[:{}:({category}:.*?)]]", regex::escape(language2));
    RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .ok()
}

fn remove_category_links(text: &str, language2: &str, category: &str) -> String {
    match category_regex(language2, category) {
        Some(regex) => regex.replace_all(text, "").into_owned(),
        None => text.to_string(),
    }
}

fn category_links(text: &str, language2: &str, category: &str) -> String {
    let Some(regex) = category_regex(language2, category) else {
        return String::new();
    };
    regex
        .captures_iter(text)
        .filter_map(|captures| captures.get(1))
        .map(|found| format!("[[{}]]\n", found.as_str()))
        .collect()
}

fn collect_existing_templates(answer: &serde_json::Value) -> HashSet<String> {
    let mut existing = HashSet::new();
    for page in answer["query"]["pages"].as_array().into_iter().flatten() {
        if page.get("missing").is_none()
            && let Some(title) = page["title"].as_str()
        {
            existing.insert(normalise_title(title));
        }
    }
    existing
}

async fn existing_templates(http: &reqwest::Client, titles: &[String]) -> HashSet<String> {
    let mut existing = HashSet::new();
    let unique: BTreeSet<&str> = titles.iter().map(String::as_str).collect();
    let titles: Vec<&str> = unique.into_iter().collect();
    for chunk in titles.chunks(50) {
        let joined = chunk.join("|");
        let params = [("action", "query"), ("titles", joined.as_str())];
        match wiki_api::api_post(http, &Wiki::commons(), &params).await {
            Ok(answer) => existing.extend(collect_existing_templates(&answer)),
            Err(e) => tracing::warn!("checking license templates on Commons failed: {e}"),
        }
    }
    existing
}

fn normalise_title(title: &str) -> String {
    let spaced = title.replace('_', " ");
    match spaced.split_once(':') {
        Some((namespace, rest)) => format!("{namespace}:{}", upper_first(rest)),
        None => upper_first(&spaced),
    }
}

/// `{{name…}}`, with its top-level fields, and the text around it.
struct Template {
    before: String,
    after: String,
    fields: Vec<String>,
}

fn extract_template(text: &str, name: &str) -> Option<Template> {
    // Find the opening braces in the original text: lower-casing can change
    // byte lengths, so an index from a lower-cased copy may not be a char
    // boundary here.
    let pattern = ["\\{\\{", &regex::escape(name)].concat();
    let opening = RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .ok()?;
    let found = opening.find(text)?;
    let start = found.start();
    let after_name = found.end();
    let next = text[after_name..].chars().next()?;
    if next != '|' && next != '}' {
        return None;
    }
    let mut depth = 1usize;
    let mut index = after_name;
    let bytes = text.as_bytes();
    let end = loop {
        if index + 1 >= bytes.len() {
            return None;
        }
        match &bytes[index..index + 2] {
            b"{{" => {
                depth += 1;
                index += 2;
            }
            b"}}" => {
                depth -= 1;
                index += 2;
                if depth == 0 {
                    break index;
                }
            }
            _ => index += 1,
        }
    };
    let body = &text[start + 2..end - 2];
    let fields = split_top_level(body).into_iter().skip(1).collect();
    Some(Template {
        before: text[..start].to_string(),
        after: text[end..].to_string(),
        fields,
    })
}

fn split_top_level(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek().is_some_and(|next| *next == '{') => {
                chars.next();
                depth += 1;
                current.push_str("{{");
            }
            '}' if chars.peek().is_some_and(|next| *next == '}') => {
                chars.next();
                depth = depth.saturating_sub(1);
                current.push_str("}}");
            }
            '|' if depth == 0 => parts.push(std::mem::take(&mut current)),
            c => current.push(c),
        }
    }
    parts.push(current);
    parts
}

fn template_pattern(template: &str) -> String {
    let mut pattern = String::new();
    for c in template.chars() {
        match c {
            '_' | ' ' => pattern.push_str("[ _]"),
            c if "\\^$.|?*+()[]{}".contains(c) => {
                pattern.push('\\');
                pattern.push(c);
            }
            c => pattern.push(c),
        }
    }
    pattern
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn replace_ci(text: &str, needle: &str, replacement: &str) -> String {
    let Ok(regex) = RegexBuilder::new(&regex::escape(needle))
        .case_insensitive(true)
        .build()
    else {
        return text.to_string();
    };
    regex.replace_all(text, NoExpand(replacement)).into_owned()
}

fn replace_regex(text: &str, pattern: &str, replacement: &str) -> String {
    let Ok(regex) = Regex::new(pattern) else {
        return text.to_string();
    };
    regex.replace_all(text, replacement).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commonshelper::source::Revision;
    use std::future::ready;

    fn source_with(text: &str, templates: &[&str], categories: &[&str]) -> SourceInfo {
        SourceInfo {
            exists: true,
            text: text.to_string(),
            templates: templates.iter().map(|s| (*s).to_string()).collect(),
            categories: categories.iter().map(|s| (*s).to_string()).collect(),
            history: Vec::new(),
        }
    }

    fn revision(timestamp: &str, user: &str, comment: &str) -> Revision {
        Revision {
            timestamp: timestamp.to_string(),
            user: user.to_string(),
            comment: comment.to_string(),
            width: 100,
            height: 200,
            size: 300,
            url: String::new(),
        }
    }

    async fn run_catalog(
        catalog: &Catalog,
        source: &SourceInfo,
        image: &str,
        language: &str,
        project: &str,
        categories: Categories,
        existing: &[&str],
    ) -> Result<UploadText, String> {
        let existing: HashSet<String> = existing.iter().map(|s| (*s).to_string()).collect();
        build_with(
            catalog,
            source,
            image,
            language,
            project,
            categories,
            |_| ready(existing.clone()),
        )
        .await
    }

    async fn run_with(
        source: &SourceInfo,
        language: &str,
        project: &str,
        categories: Categories,
        existing: &[&str],
    ) -> Result<UploadText, String> {
        let catalog = Catalog::load().unwrap();
        run_catalog(
            &catalog,
            source,
            "File:Test.jpg",
            language,
            project,
            categories,
            existing,
        )
        .await
    }

    async fn run(
        source: &SourceInfo,
        language: &str,
        project: &str,
        categories: Categories,
    ) -> Result<UploadText, String> {
        run_with(source, language, project, categories, &[]).await
    }

    async fn run_named(
        source: &SourceInfo,
        image: &str,
        language: &str,
        project: &str,
        categories: Categories,
        existing: &[&str],
    ) -> Result<UploadText, String> {
        let catalog = Catalog::load().unwrap();
        run_catalog(
            &catalog, source, image, language, project, categories, existing,
        )
        .await
    }

    fn assert_contains(text: &str, needle: &str) {
        assert!(text.contains(needle), "expected {needle:?} in:\n{text}");
    }

    #[tokio::test]
    async fn full_build_matches_expected_page() {
        let mut source = source_with("A house [[Foo|label]]", &[], &[]);
        source.history = vec![
            revision("2020-01-02T03:04:05Z", "New User", "first upload\nline2"),
            revision("2019-05-06T07:08:09Z", "Old User", "original"),
        ];
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        let expected = concat!(
            "\n== {{int:filedesc}} ==\n",
            "{{Information\n",
            "|Description={{en|A house [[:en:Foo|label]]}}\n",
            "|Source={{transferred from|en.wikipedia}}\n",
            "|Date=2019-05-06 (first version); 2020-01-02 (last version)\n",
            "|Author={{Original uploader|Old User|wikipedia|en}}.\n",
            "Later version(s) were uploaded by [[:en:User:New User|New User]] at [https://en.wikipedia.org en.wikipedia].\n",
            "|Permission=''See license section.''\n",
            "|other_versions=\n",
            "}}\n",
            "\n== {{int:license-header}} ==\n",
            "\n",
            "\n== {{Original upload log}} ==\n",
            "{{original description|en.wikipedia|Test.jpg}}\n",
            "{| class=\"wikitable filehistory\"\n",
            "! {{int:filehist-datetime}} !! {{int:filehist-dimensions}} !! {{int:filehist-user}} !! {{int:filehist-comment}}\n",
            "|-\n",
            "| 2020-01-02 03:04 || 100&times;200&times; (300 bytes) || [[:en:User:New User|New User]] || ''<nowiki>first upload line2</nowiki>''\n",
            "|-\n",
            "| 2019-05-06 07:08 || 100&times;200&times; (300 bytes) || [[:en:User:Old User|Old User]] || ''<nowiki>original</nowiki>''\n",
            "|}\n",
            "__NOTOC__\n",
            "\n{{subst:Unc}} <!-- Remove this line once you have added categories -->",
        );
        assert_eq!(built.text, expected);
        assert!(!built.is_good);
        assert!(built.warnings.is_empty());
    }

    #[tokio::test]
    async fn single_revision_uses_the_original_upload_date_template() {
        let mut source = source_with("body", &[], &[]);
        source.history = vec![revision("2020-01-02T03:04:05Z", "Alice", "note")];
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Date={{Original upload date|2020-01-02}}\n");
        assert_contains(
            &built.text,
            "|Author={{Original uploader|Alice|wikipedia|en}}\n",
        );
        assert_contains(&built.text, "| 2020-01-02 03:04 || ");
        assert!(!built.text.contains("Later version"));
    }

    #[tokio::test]
    async fn later_uploaders_are_listed_once_and_log_rows_are_sorted() {
        let mut source = source_with("body", &[], &[]);
        source.history = vec![
            revision("2020-01-02T03:04:05Z", "Alice", "newest"),
            revision("2019-01-02T03:04:05Z", "Bob", "middle"),
            revision("2018-01-02T03:04:05Z", "Alice", "oldest"),
        ];
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Author={{Original uploader|Alice|wikipedia|en}}.\nLater version(s) were uploaded by [[:en:User:Bob|Bob]] at [https://en.wikipedia.org en.wikipedia].\n",
        );
        let newest = built.text.find("| 2020-01-02 03:04 ").unwrap();
        let middle = built.text.find("| 2019-01-02 03:04 ").unwrap();
        let oldest = built.text.find("| 2018-01-02 03:04 ").unwrap();
        assert!(newest < middle);
        assert!(middle < oldest);
    }

    #[tokio::test]
    async fn image_titles_lose_their_namespace_and_are_url_encoded() {
        let source = source_with("body", &[], &[]);
        let built = run_named(
            &source,
            "File:My File.jpg",
            "en",
            "wikipedia",
            Categories::Keep,
            &[],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "{{original description|en.wikipedia|My%20File.jpg}}",
        );
    }

    #[tokio::test]
    async fn non_wikipedia_projects_prefix_links_with_project_and_language() {
        let mut source = source_with("[[Foo]]", &[], &[]);
        source.history = vec![revision("2020-01-02T03:04:05Z", "Bob", "note")];
        let built = run(&source, "de", "wiktionary", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{de|[[:wiktionary:de:Foo|]]}}\n");
        assert_contains(&built.text, "|Source={{transferred from|de.wiktionary}}\n");
        assert_contains(&built.text, "[[:wiktionary:de:User:Bob|Bob]]");
    }

    #[tokio::test]
    async fn wikisource_with_empty_language_uses_the_project_as_interwiki() {
        let source = source_with("[[Foo]]", &[], &[]);
        let built = run(&source, "", "wikisource", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description=[[:wikisource:Foo|]]\n");
        assert_contains(&built.text, "|Source={{transferred from|.wikisource}}\n");
        assert!(!built.text.contains("|Description={{|"));
    }

    #[tokio::test]
    async fn info_template_fields_are_mapped_into_the_page() {
        let source = source_with(
            "{{Information\n|Description=Ein Haus\n|Source=[http://example.com src]\n|Date=2020\n|Author=[[User:Me|Me]]\n|Permission=OK\n|other_versions=v1\n}}\nRest text",
            &[],
            &[],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Description={{en|Ein Haus<br/>\nRest text}}\n",
        );
        assert_contains(
            &built.text,
            "|Source={{transferred from|en.wikipedia}}<br/>\n(Original text : ''[http://example.com src]'')\n",
        );
        assert_contains(
            &built.text,
            "|Date=2020<br/>\n({{Original upload date|}})\n",
        );
        assert_contains(
            &built.text,
            "|Author=[[:en:User:Me|Me]].\n{{Original uploader||wikipedia|en}}\n",
        );
        assert_contains(&built.text, "|Permission=OK\n");
        assert_contains(&built.text, "|other_versions=v1\n");
    }

    #[tokio::test]
    async fn localized_info_template_keys_are_mapped() {
        let source = source_with(
            "{{Popis souboru\n|popis=Popis souboru\n|zdroj=Zdroj\n|autor=Autor\n|datum=Datum\n|povolení=Povolení\n|jiné verze=Verze\n}}",
            &[],
            &[],
        );
        let built = run(&source, "cs", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{cs|Popis souboru}}\n");
        assert_contains(
            &built.text,
            "|Source={{transferred from|cs.wikipedia}}<br/>\n(Original text : ''Zdroj'')\n",
        );
        assert_contains(
            &built.text,
            "|Date=Datum<br/>\n({{Original upload date|}})\n",
        );
        assert_contains(
            &built.text,
            "|Author=Autor.\n{{Original uploader||wikipedia|cs}}\n",
        );
        assert_contains(&built.text, "|Permission=Povolení\n");
        assert_contains(&built.text, "|other_versions=Verze\n");
    }

    #[tokio::test]
    async fn info_template_continuation_lines_and_unclosed_bodies_are_preserved() {
        let source = source_with(
            "{{Information\n|Description=Line1\nLine2\n|Source=Missing close\n",
            &[],
            &[],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|Line1\nLine2}}\n");
        assert_contains(&built.text, "|Source={{transferred from|en.wikipedia}}\n");
    }

    #[tokio::test]
    async fn german_free_text_is_not_parsed_when_an_info_template_name_is_known() {
        let source = source_with("Beschreibung: Ein Haus", &[], &[]);
        let built = run(&source, "de", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{de|Beschreibung: Ein Haus}}\n");
        assert_contains(&built.text, "|Source={{transferred from|de.wikipedia}}\n");
    }

    #[tokio::test]
    async fn already_wrapped_descriptions_are_not_wrapped_again() {
        let source = source_with("{{en|already there}}", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|already there}}\n");
    }

    #[tokio::test]
    async fn headings_around_the_description_are_removed() {
        let source = source_with("== A ==\n== B ==\nbody\n== C ==", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|body}}\n");
    }

    #[tokio::test]
    async fn list_shaped_descriptions_are_trimmed_before_wrapping() {
        let source = source_with("* item", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|* item}}\n");

        let source = source_with("# item", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|# item}}\n");
    }

    #[tokio::test]
    async fn bad_headings_are_removed_case_insensitively() {
        let source = source_with("body\n== Licensing ==\nmore\n= LIZENZ =", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|body\nmore}}\n");
    }

    #[tokio::test]
    async fn now_commons_prefix_is_removed() {
        let source = source_with("{{NowCommons|File:X}}\nbody", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|body}}\n");

        let source = source_with("{{NowCommons|File:X}}", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Description={{en|''no original description''}}\n",
        );
    }

    #[tokio::test]
    async fn confirmed_move_template_is_removed() {
        let source = source_with(
            "before {{nach commons verschieben (bestätigt)|x|y}} after",
            &[],
            &[],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|before  after}}\n");

        let source = source_with("before {{Nach Commons verschieben (bestätigt)|x", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Description={{en|before {{Nach Commons verschieben (bestätigt)|x}}\n",
        );
    }

    #[tokio::test]
    async fn categories_are_kept_or_removed() {
        let source = source_with("body\n[[Category:Keep Me]]", &[], &[]);
        let kept = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &kept.text,
            "|Description={{en|body\n[[:en:Category:Keep Me|]]}}\n",
        );
        assert_eq!(kept.text.matches("[[Category:Keep Me]]").count(), 2);
        assert!(!kept.text.contains("{{subst:Unc}}"));

        let removed = run(&source, "en", "wikipedia", Categories::Remove)
            .await
            .unwrap();
        assert_contains(&removed.text, "|Description={{en|body}}\n");
        assert!(!removed.text.contains("Keep Me"));
        assert_contains(&removed.text, "{{subst:Unc}}");
    }

    #[tokio::test]
    async fn localized_categories_are_found_and_removed() {
        let source = source_with("body [[Kategorie:Bar]]", &[], &[]);
        let kept = run(&source, "de", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&kept.text, "[[Kategorie:Bar]]");

        let removed = run(&source, "de", "wikipedia", Categories::Remove)
            .await
            .unwrap();
        assert!(!removed.text.contains("Kategorie:Bar"));
    }

    #[tokio::test]
    async fn license_templates_present_on_commons_are_kept() {
        let source = source_with("{{GFDL|Foo=bar}} text", &["GFDL"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL"],
        )
        .await
        .unwrap();
        assert_contains(&built.text, "== {{int:license-header}} ==\n{{GFDL}}\n");
        assert_contains(&built.text, "|Description={{en|text}}\n");
        assert_contains(
            &built.text,
            "|Permission=Released under the [[GNU Free Documentation License]].\n",
        );
        assert!(built.is_good);
        assert!(!built.text.contains("do not appear to exist"));
    }

    #[tokio::test]
    async fn missing_license_templates_are_listed_in_a_comment() {
        let source = source_with("{{GFDL}} text", &["GFDL"], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n<!-- Templates \"Template:GFDL\" were used in the original description page as well , but do not appear to exist on commons. -->\n",
        );
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn license_parameters_are_stitched_to_the_template() {
        let source = source_with("{{CC-BY-SA-4.0|Foo=bar}} text", &["CC-BY-SA-4.0"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:CC-BY-SA-4.0"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{CC-BY-SA-4.0|Foo=bar}}\n",
        );
        assert_contains(&built.text, "|Permission=CC-BY-SA-4.0.\n");
        assert_contains(&built.text, "|Description={{en|text}}\n");
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn self_templates_move_parameters_and_the_uploader_link() {
        let source = source_with("{{self|GFDL|CC-BY-SA-4.0|author=Me}} text", &[], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL", "Template:CC-BY-SA-4.0"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{self|author={{User at project||wikipedia|en}}|GFDL|CC-BY-SA-4.0|author=Me}}\n",
        );
        assert_contains(&built.text, "|Description={{en|text}}\n");
        assert_contains(
            &built.text,
            "|Permission=Released under the [[GNU Free Documentation License]].\n",
        );
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn self2_templates_are_treated_like_self_templates() {
        let source = source_with("{{self2|GFDL|CC-BY-SA-4.0}} text", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{self|GFDL|CC-BY-SA-4.0}}\n",
        );
        assert_contains(&built.text, "|Description={{en|text}}\n");
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn dutch_self_pd_auteur_is_rewritten() {
        let source = source_with("{{self|PD-auteur}}", &[], &[]);
        let built = run(&source, "nl", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{self|author={{User at project||wikipedia|nl}}|1=PD-self}}\n",
        );
        assert!(!built.is_good);
    }

    #[tokio::test]
    async fn gfdl_self_is_rewritten_per_language() {
        for (language, expected) in [
            ("en", "{{GFDL-user-en-no-disclaimers|Old}}"),
            ("sr", "{{GFDL-user-w|sr|Wikipedia|Old}}"),
            ("fr", "{{GFDL-user-fr|Old}}"),
        ] {
            let mut source = source_with("{{GFDL-self}}", &["GFDL-self"], &[]);
            source.history = vec![revision("2020-01-02T03:04:05Z", "Old", "")];
            let built = run_with(
                &source,
                language,
                "wikipedia",
                Categories::Keep,
                &["Template:GFDL-self", "Template:GFDL"],
            )
            .await
            .unwrap();
            assert_contains(
                &built.text,
                &format!("== {{{{int:license-header}}}} ==\n{expected}\n"),
            );
            assert!(built.is_good, "{language}");
        }
    }

    #[tokio::test]
    async fn pd_self_becomes_pd_user_w() {
        let mut source = source_with("{{PD-self|date=2020}}", &["PD-self"], &[]);
        source.history = vec![revision("2020-01-02T03:04:05Z", "Old", "")];
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:PD-self"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{PD-user-w|en|wikipedia|Old}}\n",
        );
        assert_contains(
            &built.text,
            "|Permission=Released into the public domain (by the author).\n",
        );
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn pipe_templates_keep_their_stitched_parameters() {
        let source = source_with("{{PD-user|x}} text", &["PD-user"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:PD-user-w"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{PD-user-w|en|wikipedia|x}}\n",
        );
        assert_contains(&built.text, "|Permission=PD-USER-W|EN|WIKIPEDIA.\n");
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn gfdl_12_removes_the_plain_gfdl_permission() {
        let source = source_with("{{GFDL}} {{GFDL 1.2}}", &["GFDL", "GFDL 1.2"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL", "Template:GFDL 1.2"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "|Permission=Released under the [[GNU Free Documentation License]] version 1.2.\n",
        );
        assert!(
            !built
                .text
                .contains("|Permission=Released under the [[GNU Free Documentation License]].\n")
        );
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn deprecated_licenses_only_skip_permission_on_wikipedia() {
        let source = source_with("{{PD}}", &["PD"], &[]);
        let wikipedia = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:PD"],
        )
        .await
        .unwrap();
        assert_contains(&wikipedia.text, "|Permission=''See license section.''\n");
        assert!(!wikipedia.is_good);

        let wikisource = run_with(
            &source,
            "en",
            "wikisource",
            Categories::Keep,
            &["Template:PD"],
        )
        .await
        .unwrap();
        assert_contains(
            &wikisource.text,
            "|Permission=This image is in the [[public domain]].\n",
        );
        assert!(wikisource.is_good);
    }

    #[tokio::test]
    async fn ignored_local_templates_are_removed_after_marking_good() {
        let source = source_with("{{PD-Layout}} keep", &["PD-Layout"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:PD-Layout"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n\n\n== {{Original upload log}} ==\n",
        );
        assert_contains(&built.text, "|Permission=''See license section.''\n");
        assert!(built.is_good);
        assert!(!built.text.contains("PD-Layout"));
    }

    #[tokio::test]
    async fn license_indicators_add_templates_from_the_text() {
        let source = source_with("publicdomain", &[], &[]);
        let wikipedia = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:PD"],
        )
        .await
        .unwrap();
        assert!(!wikipedia.is_good);
        assert_contains(&wikipedia.text, "|Permission=''See license section.''\n");

        let wikisource = run_with(
            &source,
            "en",
            "wikisource",
            Categories::Keep,
            &["Template:PD"],
        )
        .await
        .unwrap();
        assert!(wikisource.is_good);
        assert_contains(
            &wikisource.text,
            "|Permission=This image is in the [[public domain]].\n",
        );

        let source = source_with("ccbysa", &[], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:CC-by-sa"],
        )
        .await
        .unwrap();
        assert_contains(&built.text, "== {{int:license-header}} ==\n{{CC-by-sa}}\n");
        assert_contains(&built.text, "|Permission=CC-BY-SA.\n");
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn prevent_transfer_entries_produce_warnings() {
        let source = source_with(
            "{{NoCommons|x}} keep",
            &["NoCommons"],
            &["All non-free media (example)"],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert!(!built.is_good);
        assert_eq!(
            built.warnings,
            vec![
                "Presence of category \"All non-free media (example)\" prevents transfer to Commons!"
                    .to_string(),
                "Presence of template \"NoCommons\" prevents transfer to Commons!".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn prevent_transfer_templates_override_good_licenses() {
        let source = source_with("{{GFDL}} {{NoCommons}}", &["GFDL", "NoCommons"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL"],
        )
        .await
        .unwrap();
        assert!(!built.is_good);
        assert_eq!(built.warnings.len(), 1);
    }

    #[tokio::test]
    async fn fair_use_templates_prevent_transfer() {
        let source = source_with("{{Fair use bâtiment récent}}", &[], &[]);
        let error = run(&source, "fr", "wikipedia", Categories::Keep)
            .await
            .unwrap_err();
        assert_eq!(error, "Template prevents transfer to Commons!");
    }

    #[tokio::test]
    async fn otrs_templates_are_carried_into_the_permission() {
        let source = source_with("{{PermissionOTRS|id1}} {{OTRS|de}} {{OTRS}} text", &[], &[]);
        let built = run(&source, "de", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Permission={{PermissionOTRS|id1}}\n{{OTRS|de}}\n",
        );
        assert!(!built.text.contains("{{OTRS}}"));
    }

    #[tokio::test]
    async fn cc_by_sa_any_supersedes_other_cc_by_sa_templates() {
        let source = source_with("text", &["CC-BY-SA-4.0", "CC-BY-SA-any"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:CC-BY-SA-4.0", "Template:CC-BY-SA-any"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{CC-BY-SA-any}}\n",
        );
        assert!(!built.text.contains("{{CC-BY-SA-4.0}}"));
    }

    #[tokio::test]
    async fn license_dupes_drop_redundant_gfdl() {
        let source = source_with("{{GFDL}} {{GFDL-user|x}}", &["GFDL", "GFDL-user"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL", "Template:GFDL-user-w"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{GFDL-user-w|en|wikipedia}}\n",
        );
        assert!(!built.text.contains("{{GFDL}}"));
    }

    #[tokio::test]
    async fn final_output_rewrites_match_the_php_tool() {
        let source = source_with(
            "Http://Example\tPath |Migration=relicense a {{PD}} b {{\tPD}} c",
            &[],
            &[],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "http://ExamplePath |migration=relicense a  b {{PD}} c",
        );
    }

    #[tokio::test]
    async fn final_cleanup_removes_unwanted_original_categories() {
        let source = source_with(
            "body [[Category:Hidden categories]] [[Category:Stub icons]] [[Category:Stub_icons]]",
            &[],
            &[],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert!(!built.text.contains("[[Category:Hidden categories]]"));
        assert!(!built.text.contains("[[Category:Stub icons]]"));
        assert!(!built.text.contains("[[Category:Stub_icons]]"));
    }

    #[tokio::test]
    async fn wikiversity_beta_links_are_rewritten() {
        let source = source_with("[[Page]]", &[], &[]);
        let built = run(&source, "beta", "wikiversity", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "[[:betawikiversity:Page|]]");
        assert_contains(
            &built.text,
            "|Source={{transferred from|beta.wikiversity}}\n",
        );
    }

    #[tokio::test]
    async fn uploader_placeholder_is_filled_in() {
        let mut source = source_with(
            "{{GFDL-Utente-con-disclaimer|x}} text",
            &["GFDL-Utente-con-disclaimer"],
            &[],
        );
        source.history = vec![revision("2020-01-02T03:04:05Z", "Old", "")];
        let built = run_with(
            &source,
            "it",
            "wikipedia",
            Categories::Keep,
            &["Template:Self"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "{{Self|author={{User at project|Old|wikipedia|it}}|GFDL-it|x}}",
        );
    }

    #[tokio::test]
    async fn public_build_does_not_hit_the_network_without_candidates() {
        let catalog = Catalog::load().unwrap();
        let source = source_with("body", &[], &[]);
        let built = build(
            &reqwest::Client::new(),
            &catalog,
            &source,
            "File:Test.jpg",
            "en",
            "wikipedia",
            Categories::Keep,
        )
        .await
        .unwrap();
        assert_contains(&built.text, "|Description={{en|body}}\n");
    }

    #[tokio::test]
    async fn self_template_values_are_mapped_to_commons_names() {
        let source = source_with("{{self|Bild-GFDL}} text", &[], &[]);
        let built = run(&source, "de", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{self|author={{User at project||wikipedia|de}}|GFDL}}\n",
        );
        assert_contains(&built.text, "|Description={{de|text}}\n");
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn self_template_values_with_pipes_are_not_replaced() {
        let source = source_with("{{self|PD-user}} text", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{self|author={{User at project||wikipedia|en}}|PD-user}}\n",
        );
        assert!(!built.is_good);
    }

    #[tokio::test]
    async fn gfdl_it_removes_the_plain_gfdl_license() {
        let source = source_with("{{GFDL}} {{GFDL-it}}", &["GFDL", "GFDL-it"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL", "Template:GFDL-it"],
        )
        .await
        .unwrap();
        assert_contains(&built.text, "== {{int:license-header}} ==\n{{GFDL-it}}\n");
        assert!(!built.text.contains("{{GFDL}}"));
    }

    #[tokio::test]
    async fn gfdl_utente_is_rewritten_to_gfdl_user_it() {
        let mut source = source_with("{{GFDL-Utente}}", &["GFDL-Utente"], &[]);
        source.history = vec![revision("2020-01-02T03:04:05Z", "Old", "")];
        let built = run_with(
            &source,
            "it",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL-Utente"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{GFDL-user-it|Old}}\n",
        );
    }

    #[tokio::test]
    async fn disclaimer_templates_get_the_uploader() {
        let mut source = source_with(
            "{{GFDL-self-with-disclaimers}}",
            &["GFDL-self-with-disclaimers"],
            &[],
        );
        source.history = vec![revision("2020-01-02T03:04:05Z", "Old", "")];
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:GFDL-user-en-with-disclaimers"],
        )
        .await
        .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{GFDL-user-en-with-disclaimers|Old}}\n",
        );
    }

    #[tokio::test]
    async fn existing_templates_skips_the_api_when_there_are_no_titles() {
        let client = reqwest::Client::new();
        assert!(existing_templates(&client, &[]).await.is_empty());
    }

    #[test]
    fn invalid_regexes_leave_the_input_untouched() {
        assert_eq!(replace_regex("abc", "[", "X"), "abc");
        assert_eq!(template_pattern("a.b+c"), "a\\.b\\+c");
    }

    #[test]
    fn timestamps_lose_the_seconds() {
        assert_eq!(short_timestamp("2020-01-02T03:04:05Z"), "2020-01-02 03:04");
        assert_eq!(short_timestamp("2020-01-02T03:04:05"), "2020-01-02 03:04");
    }

    #[test]
    fn extracts_a_template_with_nested_fields() {
        let found = extract_template("before {{Self|GFDL|{{other|x}}}} after", "self").unwrap();
        assert_eq!(found.fields, ["GFDL", "{{other|x}}"]);
        assert_eq!(found.before, "before ");
        assert_eq!(found.after, " after");
        assert!(extract_template("{{selfish}}", "self").is_none());
        assert!(extract_template("no template", "self").is_none());
    }

    #[test]
    fn template_patterns_accept_spaces_and_underscores() {
        assert_eq!(template_pattern("Bild-CC-by-sa/2.0"), "Bild-CC-by-sa/2\\.0");
        assert_eq!(template_pattern("a b_c"), "a[ _]b[ _]c");
    }

    #[test]
    fn descriptions_are_combined_like_php() {
        assert_eq!(add_original_description("", "orig", None), "orig");
        assert_eq!(add_original_description("desc", "", None), "desc");
        assert_eq!(
            add_original_description("desc", "orig", None),
            "desc<br/>\n(Original text : ''orig'')"
        );
        assert_eq!(
            add_original_description("desc", "orig", Some("de")),
            "{{de|orig<br/>\ndesc}}"
        );
        assert_eq!(add_original_date("desc", "orig"), "orig<br/>\n(desc)");
        assert_eq!(add_br("a", "b"), "a<br/>\nb");
        assert_eq!(add_br("", "b"), "b");
    }

    #[test]
    fn titles_are_normalised_for_comparison() {
        assert_eq!(normalise_title("Template:pd-self"), "Template:Pd-self");
        assert_eq!(normalise_title("pd_self"), "Pd self");
    }

    #[test]
    fn image_namespaces_are_stripped_in_every_alias() {
        let catalog = Catalog::load().unwrap();
        for (input, expected) in [
            ("Image:X.jpg", "X.jpg"),
            ("Bild:Y.jpg", "Y.jpg"),
            ("File:Z.jpg", "Z.jpg"),
            ("plain.jpg", "plain.jpg"),
        ] {
            assert_eq!(remove_image_namespace(&catalog, input), expected, "{input}");
        }
    }

    #[test]
    fn category_links_are_extracted_and_removed() {
        let text = "[[Category:Foo]] [[:de:Kategorie:Bar]]";
        assert_eq!(
            remove_category_links(text, "de", "Kategorie"),
            "[[Category:Foo]] "
        );
        assert_eq!(
            category_links(text, "de", "Kategorie"),
            "[[Kategorie:Bar]]\n"
        );
    }

    #[test]
    fn german_free_text_is_parsed() {
        let parsed = parse_german(
            "Beschreibung: Ein Haus\nQuelle: Eigenes Foto\nSonstiges",
            "",
            "",
            "",
            "",
        );
        assert!(parsed.description.contains("Ein Haus"));
        assert!(parsed.description.contains("Sonstiges"));
        assert_eq!(parsed.source, "Eigenes Foto");
    }

    #[test]
    fn german_free_text_handles_every_field() {
        let parsed = parse_german(
            "* Beschreibung: Ein Haus\n* Quelle: Eigenes Foto\n* Lizenz: CC-BY-SA 4.0\n\
             * Datum: 2020-01-02\n* Fotograf: Max Muster\n* Fotograf/Zeichner: Erika\n* Unbekannt: Wert",
            "vorhandene Quelle",
            "vorhandene Genehmigung",
            "vorhandenes Datum",
            "vorhandener Autor",
        );
        assert_eq!(parsed.description, "Ein Haus\n* Unbekannt: Wert");
        assert!(parsed.source.starts_with("vorhandene Quelle"));
        assert!(parsed.source.contains("''Eigenes Foto''"));
        assert!(parsed.permission.starts_with("vorhandene Genehmigung"));
        assert!(parsed.permission.contains("''CC-BY-SA 4.0''"));
        assert_eq!(parsed.date, "2020-01-02<br/>\nvorhandenes Datum");
        assert_eq!(
            parsed.author,
            "Erika<br/>\nMax Muster<br/>\nvorhandener Autor"
        );
    }

    #[test]
    fn date_and_line_helpers_handle_empty_sides() {
        assert_eq!(add_original_date("desc", ""), "desc");
        assert_eq!(add_original_date("", "orig"), "orig");
        assert_eq!(add_br("a", ""), "a");
        assert_eq!(add_br("", ""), "");
        assert_eq!(add_br(" a ", " b "), "a<br/>\nb");
    }

    #[test]
    fn case_insensitive_and_regex_helpers() {
        assert!(contains_ci("{{PD-Self}}", "pd-self"));
        assert!(!contains_ci("{{Cc-by}}", "pd"));
        assert_eq!(replace_ci("aXbxfx", "x", "Y"), "aYbYfY");
        assert_eq!(replace_ci("A$1B", "$1", "X"), "AXB");
        assert_eq!(replace_regex("abc123", r"\d+", "N"), "abcN");
    }

    #[test]
    fn template_extraction_handles_empty_and_unterminated_bodies() {
        assert!(extract_template("{{self", "self").is_none());
        assert!(extract_template("{{self|x", "self").is_none());
        assert_eq!(
            extract_template("{{self}}", "self").unwrap().fields.len(),
            0
        );
        let found = extract_template("a {{self2|x|y}} b", "self2").unwrap();
        assert_eq!(found.fields, ["x", "y"]);
        assert_eq!(found.before, "a ");
        assert_eq!(found.after, " b");
    }

    #[test]
    fn top_level_fields_keep_nested_pipes() {
        assert_eq!(split_top_level("a|{{b|c}}|d"), ["a", "{{b|c}}", "d"]);
        assert_eq!(split_top_level("no pipes"), ["no pipes"]);
        assert_eq!(split_top_level("a}}b"), ["a}}b"]);
    }

    #[test]
    fn self_templates_are_fixed_from_the_text() {
        let catalog = Catalog::load().unwrap();
        assert_eq!(
            fix_self_template(&catalog, "GFDL", "{{GFDL|Selbstgemacht}}"),
            "GFDL-self"
        );
        assert_eq!(
            fix_self_template(&catalog, "PD", "{{PD|eigenes Foto}}"),
            "PD-self"
        );
        assert_eq!(fix_self_template(&catalog, "PD", "{{PD}}"), "PD");
        assert_eq!(
            fix_self_template(&catalog, "CC-BY", "selbstgemacht"),
            "CC-BY"
        );
    }

    #[test]
    fn good_templates_include_cc_pd_and_listed_names() {
        let catalog = Catalog::load().unwrap();
        assert!(is_good_template(&catalog, "CC-BY-SA-4.0"));
        assert!(is_good_template(&catalog, "PD-self"));
        assert!(is_good_template(&catalog, "BSD"));
        assert!(!is_good_template(&catalog, "Foobar"));
    }

    #[test]
    fn information_keys_are_mapped_case_insensitively() {
        let catalog = Catalog::load().unwrap();
        let mut key = "POPIS".to_string();
        map_information_key(&catalog, &mut key);
        assert_eq!(key, "Beschreibung");

        let mut unknown = "Anders".to_string();
        map_information_key(&catalog, &mut unknown);
        assert_eq!(unknown, "Anders");
    }

    #[test]
    fn finnish_information_keys_are_filled_in() {
        let mut data: BTreeMap<String, String> = [
            ("Kuvaus", "K"),
            ("lähde", "L"),
            ("Päiväys", "P"),
            ("tekijänoikeuksien haltija", "T"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        fix_localized_info_table("fi", &mut data);
        assert_eq!(data["Beschreibung"], "K");
        assert_eq!(data["Quelle"], "L");
        assert_eq!(data["Datum"], "P");
        assert_eq!(data["Urheber"], "T");

        let mut existing = BTreeMap::from([
            ("Beschreibung".to_string(), "orig".to_string()),
            ("Kuvaus".to_string(), "new".to_string()),
        ]);
        fix_localized_info_table("fi", &mut existing);
        assert_eq!(existing["Beschreibung"], "orig");

        let mut other = BTreeMap::from([("Kuvaus".to_string(), "K".to_string())]);
        fix_localized_info_table("de", &mut other);
        assert!(!other.contains_key("Beschreibung"));
    }

    #[test]
    fn missing_categories_and_namespaces_are_harmless() {
        assert_eq!(category_links("no cats", "de", "Kategorie"), "");
        assert_eq!(
            remove_category_links("no cats", "de", "Kategorie"),
            "no cats"
        );
        let catalog = Catalog::load().unwrap();
        assert_eq!(
            remove_image_namespace(&catalog, "image:With:Colon.png"),
            "With:Colon.png"
        );
        assert_eq!(normalise_title("Template:Foo_bar"), "Template:Foo bar");
        assert_eq!(short_timestamp(""), "");
    }

    #[tokio::test]
    async fn german_free_text_is_used_when_the_info_template_name_is_absent() {
        let mut catalog = Catalog::load().unwrap();
        catalog.helper.info_template_names.remove("de");
        let source = source_with(
            "* Beschreibung: Ein Haus\n* Quelle: Eigenes Foto\n* Datum: 2020\n\
             * Fotograf: Me\n* Lizenz: CC-BY-SA 4.0\nSonstiges",
            &[],
            &[],
        );
        let built = run_catalog(
            &catalog,
            &source,
            "File:Test.jpg",
            "de",
            "wikipedia",
            Categories::Keep,
            &[],
        )
        .await
        .unwrap();
        assert_contains(&built.text, "|Description={{de|Ein Haus\nSonstiges}}\n");
        assert_contains(
            &built.text,
            "|Source={{transferred from|de.wikipedia}}<br/>\n(Original text : ''Eigenes Foto'')\n",
        );
        assert_contains(&built.text, "|Date=2020<br/>\n{{Original upload date|}}\n");
        assert_contains(
            &built.text,
            "|Author=Me<br/>\n{{Original uploader||wikipedia|de}}\n",
        );
        assert_contains(&built.text, "|Permission=CC-BY-SA 4.0\n");
    }

    #[tokio::test]
    async fn self_templates_keep_deprecated_and_unrelated_licenses() {
        let source = source_with("{{self|GFDL}} body", &["PD", "CC-BY-SA-4.0"], &[]);
        let built = run_with(
            &source,
            "en",
            "wikipedia",
            Categories::Keep,
            &["Template:PD", "Template:CC-BY-SA-4.0"],
        )
        .await
        .unwrap();
        assert_contains(&built.text, "{{CC-BY-SA-4.0}}");
        assert_contains(
            &built.text,
            "{{self|author={{User at project||wikipedia|en}}|GFDL}}",
        );
        assert_contains(
            &built.text,
            "|Permission=CC-BY-SA-4.0; Released under the [[GNU Free Documentation License]].\n",
        );
        assert!(built.is_good);
        assert!(!built.text.contains("do not appear to exist"));
    }

    #[tokio::test]
    async fn self_template_good_licenses_contribute_permission() {
        let source = source_with("{{self|CC-BY-SA-4.0}} body", &["CC-BY-SA-4.0"], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n{{self|author={{User at project||wikipedia|en}}|CC-BY-SA-4.0}}\n",
        );
        assert_contains(&built.text, "|Permission=CC-BY-SA-4.0.\n");
        assert!(built.is_good);
    }

    #[tokio::test]
    async fn information_templates_are_not_licensed_or_listed_missing() {
        let source = source_with(
            "{{Popis souboru\n|popis=Popis\n}}",
            &["Information", "Popis souboru"],
            &[],
        );
        let built = run(&source, "cs", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{cs|Popis}}\n");
        assert_contains(
            &built.text,
            "== {{int:license-header}} ==\n\n\n== {{Original upload log}} ==\n",
        );
        assert!(!built.text.contains("do not appear to exist"));
        assert!(!built.is_good);
    }

    #[tokio::test]
    async fn information_template_handles_flags_and_empty_values() {
        let source = source_with(
            "{{Information\n|Description=Line\n|JustAFlag\n|Source=Src\n}}",
            &[],
            &[],
        );
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|Line}}\n");
        assert_contains(
            &built.text,
            "|Source={{transferred from|en.wikipedia}}<br/>\n(Original text : ''Src'')\n",
        );
        assert_contains(&built.text, "|Permission=''See license section.''\n");
    }

    #[tokio::test]
    async fn information_template_with_empty_trailing_field_defaults_description() {
        let source = source_with("{{Information\n|Description=\n}}", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Description={{en|''no original description''}}\n",
        );
    }

    #[tokio::test]
    async fn information_template_lookup_is_case_insensitive() {
        let source = source_with("{{information\n|description=Case\n}}\nrest", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|Case<br/>\nrest}}\n");
    }

    #[tokio::test]
    async fn missing_source_language_categories_are_skipped() {
        let source = source_with("body [[Category:Foo]]", &[], &[]);
        let removed = run(&source, "xx", "wikipedia", Categories::Remove)
            .await
            .unwrap();
        assert_contains(&removed.text, "|Description={{xx|body}}\n");

        let kept = run(&source, "xx", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &kept.text,
            "|Description={{xx|body [[:xx:Category:Foo|]]}}\n",
        );
        assert_contains(&kept.text, "[[Category:Foo]]");
    }

    #[tokio::test]
    async fn heading_only_descriptions_become_empty() {
        let source = source_with("== Heading ==", &[], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(
            &built.text,
            "|Description={{en|''no original description''}}\n",
        );
    }

    #[tokio::test]
    async fn literal_self_templates_are_dropped_without_a_license() {
        let source = source_with("{{self|GFDL}} body", &["Self", "Self2"], &[]);
        let built = run(&source, "en", "wikipedia", Categories::Keep)
            .await
            .unwrap();
        assert_contains(&built.text, "|Description={{en|body}}\n");
        assert!(!built.text.contains("Template:Self"));
        assert!(!built.text.contains("Template:Self2"));
        assert!(built.is_good);
    }

    #[test]
    fn existing_template_responses_keep_only_present_titles() {
        let answer = serde_json::json!({"query": {"pages": [
            {"title": "Template:pd-self"},
            {"title": "Template:foo_bar"},
            {"title": "Template:Missing", "missing": ""},
            {"missing": true},
            {"title": 5}
        ]}});
        assert_eq!(
            collect_existing_templates(&answer),
            HashSet::from([
                "Template:Pd-self".to_string(),
                "Template:Foo bar".to_string(),
            ])
        );
        assert!(collect_existing_templates(&serde_json::json!({})).is_empty());
        assert!(
            collect_existing_templates(&serde_json::json!({"query": {"pages": "bad"}})).is_empty()
        );
    }

    #[test]
    fn invalid_category_patterns_are_ignored() {
        assert_eq!(remove_category_links("keep", "de", "["), "keep");
        assert_eq!(category_links("keep", "de", "["), "");
    }

    #[test]
    fn rewrite_license_drops_redundant_disclaimer_self_templates() {
        let catalog = Catalog::load().unwrap();
        let license = rewrite_license(
            &catalog,
            "en",
            "wikipedia",
            "Old",
            "{{GFDL-user-en-no-disclaimers}}\n{{GFDL-self-no-disclaimers}}".to_string(),
            &[],
        );
        assert_eq!(license, "{{GFDL-user-en-no-disclaimers|Old}}");
    }

    #[test]
    fn combining_self2_licenses_tracks_their_parameters() {
        let mut licenses =
            BTreeMap::from([("Template:Self2".to_string(), "Template:Self2".to_string())]);
        let license = combine_licenses(&["Template:Self2|GFDL|bar".to_string()], &mut licenses);
        assert_eq!(license, "{{Self2|GFDL|bar}}");
        assert!(licenses.is_empty());
    }
}
