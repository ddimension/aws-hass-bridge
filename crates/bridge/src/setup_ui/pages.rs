//! HTML of the setup UI (English, no JavaScript). Every dynamic value goes through [`esc`];
//! password fields are always rendered empty.

use super::jobs::{Job, JobState};
use super::store::Mode;

pub const REGIONS: [&str; 3] = ["eu-west-1", "us-east-1", "us-west-2"];
pub const LOCALES: [&str; 11] = [
    "de-DE", "en-US", "en-GB", "en-CA", "en-AU", "en-IN", "fr-FR", "fr-CA", "es-ES", "it-IT",
    "ja-JP",
];
pub const REDIRECT_URI: &str = "https://localhost/ahb-setup";

/// Forms carry this marker; `layout` swaps in the real token.
pub const CSRF_PLACEHOLDER: &str = "<csrf>"; // user values are escaped, so they cannot contain it

pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
    o
}

const CSS: &str = "body{font-family:system-ui,sans-serif;margin:0;background:#f4f4f4;color:#222}\
nav{background:#03a9f4;padding:.6em 1em}nav a{color:#fff;margin-right:1em;text-decoration:none}\
main{max-width:46em;margin:1em auto;padding:0 1em}\
section{background:#fff;border-radius:6px;padding:1em;margin-bottom:1em}\
label{display:block;margin:.7em 0 .2em;font-weight:600}\
input[type=text],input[type=password],input[type=url],select,textarea{width:100%;box-sizing:border-box;padding:.4em}\
button{background:#03a9f4;color:#fff;border:0;border-radius:4px;padding:.6em 1.2em;margin-top:1em;cursor:pointer}\
button.danger{background:#c62828}pre{background:#111;color:#ddd;padding:.8em;overflow:auto;border-radius:4px;max-height:30em}\
.ok{color:#2e7d32}.todo{color:#888}.err{background:#fdecea;border-left:4px solid #c62828;padding:.6em 1em}\
.note{background:#fff8e1;border-left:4px solid #f9a825;padding:.6em 1em}small{color:#666}";

pub struct Page<'a> {
    pub base: &'a str,
    /// Per-process CSRF token, put into every form
    pub csrf: &'a str,
    pub title: &'a str,
    /// Auto refresh in seconds (running job)
    pub refresh: Option<u32>,
    pub body: String,
}

pub fn layout(p: &Page) -> String {
    let b = esc(p.base);
    let refresh = p
        .refresh
        .map(|s| format!("<meta http-equiv=\"refresh\" content=\"{s}\">"))
        .unwrap_or_default();
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">{refresh}\
         <title>{} - Alexa Bridge</title><style>{CSS}</style></head><body>\
         <nav><a href=\"{b}/\">Setup</a><a href=\"{b}/status\">Status</a>\
         <a href=\"{b}/remove\">Remove everything</a></nav><main><h1>{}</h1>{}</main></body></html>",
        esc(p.title),
        esc(p.title),
        p.body.replace(CSRF_PLACEHOLDER, &esc(p.csrf))
    )
}

pub fn error_box(msg: &str) -> String {
    format!("<p class=\"err\">{}</p>", esc(msg))
}

pub fn note_box(html: &str) -> String {
    format!("<p class=\"note\">{html}</p>")
}

fn form(base: &str, path: &str, inner: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{}{path}\"><input type=\"hidden\" name=\"csrf\" value=\"{CSRF_PLACEHOLDER}\">{inner}</form>",
        esc(base)
    )
}

fn input(name: &str, label: &str, kind: &str, value: &str, extra: &str) -> String {
    let v = if kind == "password" {
        String::new() // never echo a secret
    } else {
        format!(" value=\"{}\"", esc(value))
    };
    format!(
        "<label for=\"{name}\">{label}</label><input id=\"{name}\" name=\"{name}\" type=\"{kind}\"{v} {extra}>"
    )
}

/// The AWS access key fields, or a hint that the key is held in memory.
pub fn aws_fields(held: bool) -> String {
    if held {
        return "<p class=\"ok\">AWS credentials are held in memory (forgotten after 30 minutes of inactivity). \
                New values below overwrite them.</p>"
            .to_string()
            + &aws_inputs(false);
    }
    aws_inputs(true)
}

fn aws_inputs(required: bool) -> String {
    let req = if required { "required" } else { "" };
    [
        input(
            "aws_key_id",
            "AWS Access Key ID",
            "text",
            "",
            &format!("autocomplete=\"off\" {req}"),
        ),
        input(
            "aws_secret",
            "AWS Secret Access Key",
            "password",
            "",
            &format!("autocomplete=\"off\" {req}"),
        ),
        input(
            "aws_token",
            "Session Token (optional)",
            "password",
            "",
            "autocomplete=\"off\"",
        ),
    ]
    .concat()
}

pub struct Step<'a> {
    pub label: &'a str,
    pub path: &'a str,
    pub done: bool,
}

pub fn dashboard(base: &str, mode: Mode, steps: &[Step], held: bool) -> String {
    let mut o = String::new();
    if mode == Mode::External {
        o.push_str(
            "<section><h2>Set up externally (e.g. OpenTofu)</h2>\
             <p>The config folder contains a <code>config.toml</code> but no <code>setup.json</code>, \
             so the AWS resources and the skill were not created by this wizard. \
             Setup and removal are therefore disabled; the check (doctor) is available under \
             <a href=\"",
        );
        o.push_str(&esc(base));
        o.push_str("/status\">Status</a>.</p></section>");
        return o;
    }
    o.push_str("<section><p>You can repeat the steps as often as you like. AWS keys and Amazon secrets stay in memory only and are never written to disk.</p><ol>");
    for s in steps {
        let mark = if s.done {
            "<span class=\"ok\">&#10003;</span>"
        } else {
            "<span class=\"todo\">&#9675;</span>"
        };
        o.push_str(&format!(
            "<li>{mark} <a href=\"{}{}\">{}</a></li>",
            esc(base),
            s.path,
            esc(s.label)
        ));
    }
    o.push_str("</ol>");
    if held {
        o.push_str(&form(
            base,
            "/forget",
            "<button type=\"submit\">Forget credentials held in memory</button>",
        ));
    }
    o.push_str("</section>");
    o
}

pub fn amazon(base: &str, client_id: &str, secret_held: bool, error: Option<&str>) -> String {
    let mut o = String::new();
    if let Some(e) = error {
        o.push_str(&error_box(e));
    }
    o.push_str(
        "<section><h2>1. Amazon developer account and Login with Amazon</h2>\
         <p>The skill runs in your own Amazon developer account. You need:</p><ol>\
         <li>A developer account at <a href=\"https://developer.amazon.com/\" target=\"_blank\" rel=\"noreferrer\">developer.amazon.com</a> \
         (use the Amazon account you also use for Alexa).</li>\
         <li>There, under <em>Login with Amazon</em>, create a <strong>security profile</strong> (any name and description, \
         any privacy URL).</li>\
         <li>In the profile, under <em>Web Settings</em>, add to <strong>Allowed Return URLs</strong>: \
         <code>https://localhost/ahb-setup</code></li>\
         <li>Enter the <strong>Client ID</strong> and <strong>Client Secret</strong> here.</li></ol>\
         <p><small>You choose the name and region of the AWS resources in the next step (default: eu-west-1 for Europe).</small></p>",
    );
    let mut inner = input(
        "client_id",
        "Client ID",
        "text",
        client_id,
        "required autocomplete=\"off\"",
    );
    inner.push_str(&input(
        "client_secret",
        if secret_held {
            "Client Secret (held in memory; enter again only to change it)"
        } else {
            "Client Secret"
        },
        "password",
        "",
        if secret_held {
            "autocomplete=\"off\""
        } else {
            "required autocomplete=\"off\""
        },
    ));
    inner.push_str("<button type=\"submit\">Save</button>");
    o.push_str(&form(base, "/amazon", &inner));
    o.push_str("</section>");
    o
}

pub struct AwsForm<'a> {
    pub region: &'a str,
    pub name: &'a str,
    pub auto_approve: bool,
    pub key_held: bool,
    pub policy_json: &'a str,
    pub error: Option<&'a str>,
}

pub fn aws(base: &str, f: &AwsForm) -> String {
    let mut o = String::new();
    if let Some(e) = f.error {
        o.push_str(&error_box(e));
    }
    o.push_str(
        "<section><h2>2. Set up AWS</h2>\
         <p>The wizard creates the IoT thing, certificate, rules, DynamoDB table and Lambda function in your AWS account \
         (the same resources as the OpenTofu module). For this it needs, once, an access key of an IAM user with \
         the policy shown below. You can delete the key afterwards; you need it again to remove everything.</p>\
         <details><summary>Show required IAM policy</summary>\
         <p>Create it as a <strong>customer managed policy</strong> (it is too long for an inline policy) and attach it to the user. \
         It applies to the name chosen below.</p><pre>",
    );
    o.push_str(&esc(f.policy_json));
    o.push_str("</pre></details>");
    let mut inner = aws_fields(f.key_held);
    inner.push_str("<label for=\"region\">Region</label><select id=\"region\" name=\"region\">");
    for r in REGIONS {
        let sel = if r == f.region { " selected" } else { "" };
        inner.push_str(&format!("<option{sel}>{}</option>", esc(r)));
    }
    inner.push_str("</select>");
    inner.push_str(&input(
        "name",
        "Name (lowercase letters, digits, hyphen)",
        "text",
        f.name,
        "required pattern=\"[a-z0-9-]{1,48}\"",
    ));
    let checked = if f.auto_approve { " checked" } else { "" };
    inner.push_str(&format!(
        "<label><input type=\"checkbox\" name=\"auto_approve\" value=\"on\"{checked}> \
         Allow other Amazon accounts to link (they see nothing until you assign them in Home Assistant)</label>"
    ));
    inner.push_str("<button type=\"submit\">Set up AWS</button>");
    o.push_str(&form(base, "/aws", &inner));
    o.push_str("</section>");
    o
}

pub fn login(
    base: &str,
    url: Option<&str>,
    secret_held: bool,
    key_held: bool,
    error: Option<&str>,
) -> String {
    let mut o = String::new();
    if let Some(e) = error {
        o.push_str(&error_box(e));
    }
    o.push_str(
        "<section><h2>3. Sign in to Amazon</h2>\
         <p>The wizard needs permission, once, to manage your skill. This works without a callback into Home Assistant:</p>",
    );
    o.push_str(&form(
        base,
        "/login/url",
        "<button type=\"submit\">Create sign-in link</button>",
    ));
    if let Some(u) = url {
        o.push_str(&format!(
            "<ol><li>Open the link, sign in to Amazon and allow access: <a href=\"{0}\" target=\"_blank\" rel=\"noreferrer\">Sign in to Amazon</a></li>\
             <li>The browser then shows a connection error for <code>https://localhost/ahb-setup</code>. This is expected: \
             copy the complete address from the address bar and paste it here.</li></ol>",
            esc(u)
        ));
        let mut inner = input(
            "redirect_url",
            "Address from the address bar",
            "text",
            "",
            "required autocomplete=\"off\"",
        );
        if !secret_held {
            inner.push_str(&input(
                "client_secret",
                "Client Secret (Login with Amazon)",
                "password",
                "",
                "required autocomplete=\"off\"",
            ));
        }
        if !key_held {
            inner.push_str(&aws_fields(false));
        }
        inner.push_str("<button type=\"submit\">Sign in</button>");
        o.push_str(&form(base, "/login", &inner));
    }
    o.push_str("</section>");
    o
}

pub struct SkillForm<'a> {
    pub name: &'a str,
    pub locale: &'a str,
    pub countries: &'a str,
    pub privacy_url: &'a str,
    pub key_held: bool,
    pub error: Option<&'a str>,
}

pub fn skill(base: &str, f: &SkillForm) -> String {
    let mut o = String::new();
    if let Some(e) = f.error {
        o.push_str(&error_box(e));
    }
    o.push_str(
        "<section><h2>4. Create the Alexa skill</h2>\
         <p>Creates the skill (or updates it), imports the manifest and icons, sets up account linking and \
         stores the skill credentials for the Lambda function.</p>",
    );
    let mut inner = input("skill_name", "Skill name", "text", f.name, "required");
    inner.push_str("<label for=\"locale\">Language</label><select id=\"locale\" name=\"locale\">");
    for l in LOCALES {
        let sel = if l == f.locale { " selected" } else { "" };
        inner.push_str(&format!("<option{sel}>{}</option>", esc(l)));
    }
    inner.push_str("</select>");
    inner.push_str(&input(
        "countries",
        "Countries (two-letter codes, comma-separated)",
        "text",
        f.countries,
        "required pattern=\"[A-Za-z]{2}(,\\s*[A-Za-z]{2})*\"",
    ));
    inner.push_str(&input(
        "privacy_url",
        "Privacy policy URL (optional, required for beta tests)",
        "url",
        f.privacy_url,
        "",
    ));
    inner.push_str(
        "<label for=\"beta\">Beta testers (optional, e-mail addresses, one per line) &ndash; e.g. for a second Amazon account</label>\
         <textarea id=\"beta\" name=\"beta_testers\" rows=\"3\"></textarea>",
    );
    if !f.key_held {
        inner.push_str(&aws_fields(false));
    }
    inner.push_str("<button type=\"submit\">Create / update skill</button>");
    o.push_str(&form(base, "/skill", &inner));
    o.push_str("</section>");
    o
}

pub struct FinishView<'a> {
    pub name: &'a str,
    pub iot_endpoint: &'a str,
    pub written: bool,
    pub error: Option<&'a str>,
}

pub fn finish(base: &str, v: &FinishView) -> String {
    let mut o = String::new();
    if let Some(e) = v.error {
        o.push_str(&error_box(e));
    }
    o.push_str("<section><h2>5. Done</h2>");
    if v.written {
        o.push_str(
            "<p class=\"ok\">The configuration (<code>config.toml</code>) has been written. The add-on now starts the bridge by itself \
             (this can take a few seconds; otherwise restart the add-on).</p>\
             <p>Then:</p><ol>\
             <li>In the Alexa app, under <em>More &rarr; Skills &amp; Games &rarr; Your Skills &rarr; Dev</em>, enable the skill and \
             link it to your Amazon account.</li>\
             <li>In Home Assistant, add the <em>AWS Hass Bridge</em> integration (Settings &rarr; Devices &amp; services; \
             if the add-on has just installed it, restart Home Assistant once).</li>\
             <li>Under Settings &rarr; Repairs, &ldquo;New Alexa account&rdquo; appears: assign an HA user to the account. \
             You choose which entities Alexa sees in the integration options.</li></ol>",
        );
    } else {
        o.push_str(&format!(
            "<p>Writes the bridge configuration: thing <code>{}</code>, endpoint <code>{}</code>, certificate and key from the \
             config folder, access to Home Assistant through the Supervisor. The add-on options <em>deny</em> and <em>cameras</em> \
             are copied over.</p>",
            esc(v.name),
            esc(v.iot_endpoint)
        ));
        o.push_str(&form(
            base,
            "/finish",
            "<button type=\"submit\">Write configuration</button>",
        ));
    }
    o.push_str("</section>");
    o
}

pub fn status(base: &str, mode: Mode, key_held: bool, doctor_only_hint: bool) -> String {
    let mut o = String::from("<section>");
    let mut inner = String::new();
    if mode == Mode::External {
        o.push_str("<p>Checks the bridge configuration, certificate and Home Assistant access (<code>doctor</code>).</p>");
    } else {
        o.push_str(
            "<p>Checks the AWS resources (<code>aws-setup status</code>), the skill (<code>skill status</code>) and, if present, \
             the bridge configuration (<code>doctor</code>). This needs the AWS key.</p>",
        );
        inner.push_str(&aws_fields(key_held));
    }
    if doctor_only_hint {
        o.push_str("<p class=\"note\">No <code>config.toml</code> yet: doctor is skipped.</p>");
    }
    inner.push_str("<button type=\"submit\">Check</button>");
    o.push_str(&form(base, "/status", &inner));
    o.push_str("</section>");
    o
}

pub fn remove(base: &str, name: &str, key_held: bool, error: Option<&str>) -> String {
    let mut o = String::new();
    if let Some(e) = error {
        o.push_str(&error_box(e));
    }
    o.push_str(&format!(
        "<section><h2>Remove everything</h2>\
         <p>This happens in order:</p><ol>\
         <li>The Alexa skill is deleted in the developer account (if it was created).</li>\
         <li>All AWS resources created by this wizard are deleted (Lambda, table, IoT thing and certificate, \
         rules, roles, updater user, SSM parameters, log groups). Resources it did not create are kept.</li>\
         <li>Only when that has succeeded are the certificate, key, <code>config.toml</code> and the setup files in the \
         config folder deleted.</li></ol>\
         <p>You have to remove the integration in Home Assistant and the Alexa devices yourself. Afterwards the bridge in the add-on keeps running with deleted credentials: \
         <strong>stop the add-on (or restart it) when this is done</strong>.</p>\
         <p class=\"note\">To confirm, type the name <strong>{}</strong>.</p>",
        esc(name)
    ));
    let mut inner = input(
        "confirm",
        "Name",
        "text",
        "",
        "required autocomplete=\"off\"",
    );
    inner.push_str(&aws_fields(key_held));
    inner.push_str("<button class=\"danger\" type=\"submit\">Remove everything</button>");
    o.push_str(&form(base, "/remove", &inner));
    o.push_str("</section>");
    o
}

pub fn job(base: &str, j: &Job) -> (String, Option<u32>) {
    let mut o = format!("<section><small>Job {}</small>", j.id);
    let (txt, refresh) = match j.state {
        JobState::Running => (
            "<p>Running &hellip; (this page refreshes itself)</p>",
            Some(2),
        ),
        JobState::Succeeded => ("<p class=\"ok\">Finished without errors.</p>", None),
        JobState::Failed => (
            "<p class=\"err\">Finished with an error. You can repeat the steps after fixing the problem.</p>",
            None,
        ),
    };
    o.push_str(txt);
    o.push_str("<pre>");
    o.push_str(&esc(&j.lines.join("\n")));
    o.push_str("</pre>");
    if j.state != JobState::Running {
        o.push_str(&format!(
            "<p><a href=\"{}{}\">Continue</a></p>",
            esc(base),
            esc(&j.next)
        ));
    }
    o.push_str("</section>");
    (o, refresh)
}
