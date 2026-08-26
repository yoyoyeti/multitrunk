use std::collections::BTreeMap;
use std::path::Path;

pub fn render_map(template: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        match after.find("}}") {
            Some(close) => {
                let key = after[..close].trim();
                match vars.get(key) {
                    Some(v) => out.push_str(v),
                    None => {
                        out.push_str("{{ ");
                        out.push_str(key);
                        out.push_str(" }}");
                    }
                }
                rest = &after[close + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn render(template: &str, task: &str, task_dir: &Path, root: &Path) -> String {
    let mut vars = BTreeMap::new();
    vars.insert("task".to_string(), task.to_string());
    vars.insert(
        "task_dir".to_string(),
        task_dir.to_string_lossy().into_owned(),
    );
    vars.insert("root".to_string(), root.to_string_lossy().into_owned());
    render_map(template, &vars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;

    #[test]
    fn render_map_expands_and_preserves_unknown() {
        let mut vars = BTreeMap::new();
        vars.insert("repo".to_string(), "api".to_string());
        assert_eq!(
            render_map("{{ repo }}/x-{{ nope }}", &vars),
            "api/x-{{ nope }}"
        );
    }

    #[test]
    fn substitutes_task_dir() {
        let got = render(
            "{{ task_dir }}/build_out",
            "foo",
            Path::new("/w/trees/foo"),
            Path::new("/w"),
        );
        assert_eq!(got, "/w/trees/foo/build_out");
    }

    #[test]
    fn substitutes_task_and_tolerates_spacing() {
        let got = render(
            "x-{{task}}-{{  task  }}",
            "foo",
            Path::new("/w/trees/foo"),
            Path::new("/w"),
        );
        assert_eq!(got, "x-foo-foo");
    }

    #[test]
    fn substitutes_root() {
        let got = render(
            "{{ root }}/.cache/cargo",
            "foo",
            Path::new("/w/trees/foo"),
            Path::new("/w"),
        );
        assert_eq!(got, "/w/.cache/cargo");
    }

    #[test]
    fn leaves_unknown_vars_verbatim() {
        let got = render(
            "{{ nope }}",
            "foo",
            Path::new("/w/trees/foo"),
            Path::new("/w"),
        );
        assert_eq!(got, "{{ nope }}");
    }
}
