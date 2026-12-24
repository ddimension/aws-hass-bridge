//! HTML of the setup UI (German, no JavaScript). Every dynamic value goes through [`esc`];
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
        "<!doctype html><html lang=\"de\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">{refresh}\
         <title>{} - Alexa Bridge</title><style>{CSS}</style></head><body>\
         <nav><a href=\"{b}/\">Einrichtung</a><a href=\"{b}/status\">Status</a>\
         <a href=\"{b}/remove\">Alles entfernen</a></nav><main><h1>{}</h1>{}</main></body></html>",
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
        return "<p class=\"ok\">AWS-Zugangsdaten sind im Arbeitsspeicher (werden nach 30 Minuten Inaktivit&auml;t vergessen). \
                Neue Werte unten &uuml;berschreiben sie.</p>"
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
            "<section><h2>Extern eingerichtet (z.&nbsp;B. OpenTofu)</h2>\
             <p>Im Konfigurationsordner liegt eine <code>config.toml</code>, aber keine <code>setup.json</code>. \
             Die AWS-Ressourcen und der Skill wurden also nicht von diesem Assistenten angelegt. \
             Einrichtung und Entfernen sind deshalb abgeschaltet; die Pr&uuml;fung (doctor) steht unter \
             <a href=\"",
        );
        o.push_str(&esc(base));
        o.push_str("/status\">Status</a> bereit.</p></section>");
        return o;
    }
    o.push_str("<section><p>Die Schritte lassen sich beliebig oft wiederholen. AWS-Schl&uuml;ssel und Amazon-Geheimnisse bleiben nur im Arbeitsspeicher und werden nie auf die Platte geschrieben.</p><ol>");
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
            "<button type=\"submit\">Zugangsdaten im Speicher vergessen</button>",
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
        "<section><h2>1. Amazon-Entwicklerkonto und Login with Amazon</h2>\
         <p>Der Skill l&auml;uft in deinem eigenen Amazon-Entwicklerkonto. Dazu brauchst du:</p><ol>\
         <li>Ein Entwicklerkonto auf <a href=\"https://developer.amazon.com/\" target=\"_blank\" rel=\"noreferrer\">developer.amazon.com</a> \
         (mit dem Amazon-Konto, mit dem du auch Alexa nutzt).</li>\
         <li>Dort unter <em>Login with Amazon</em> ein <strong>Sicherheitsprofil</strong> anlegen (Name und Beschreibung frei, \
         Datenschutz-URL beliebig).</li>\
         <li>Im Profil unter <em>Web Settings</em> bei <strong>Allowed Return URLs</strong> eintragen: \
         <code>https://localhost/ahb-setup</code></li>\
         <li><strong>Client ID</strong> und <strong>Client Secret</strong> hier eintragen.</li></ol>\
         <p><small>Name und Region der AWS-Ressourcen w&auml;hlst du im n&auml;chsten Schritt (Standard: eu-west-1 f&uuml;r Europa).</small></p>",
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
            "Client Secret (im Speicher, nur zum &Auml;ndern neu eingeben)"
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
    inner.push_str("<button type=\"submit\">Speichern</button>");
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
        "<section><h2>2. AWS einrichten</h2>\
         <p>Der Assistent legt IoT-Ding, Zertifikat, Regeln, DynamoDB-Tabelle und die Lambda-Funktion in deinem AWS-Konto an \
         (dieselben Ressourcen wie das OpenTofu-Modul). Daf&uuml;r braucht er einmalig einen Zugriffsschl&uuml;ssel eines IAM-Benutzers mit \
         der unten gezeigten Richtlinie. Den Schl&uuml;ssel kannst du danach l&ouml;schen; zum Entfernen brauchst du ihn wieder.</p>\
         <details><summary>Ben&ouml;tigte IAM-Richtlinie anzeigen</summary>\
         <p>Als <strong>vom Kunden verwaltete Richtlinie</strong> anlegen (sie ist zu lang f&uuml;r eine Inline-Richtlinie) und dem Benutzer zuweisen. \
         Sie gilt f&uuml;r den unten gew&auml;hlten Namen.</p><pre>",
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
        "Name (Kleinbuchstaben, Ziffern, Bindestrich)",
        "text",
        f.name,
        "required pattern=\"[a-z0-9-]{1,48}\"",
    ));
    let checked = if f.auto_approve { " checked" } else { "" };
    inner.push_str(&format!(
        "<label><input type=\"checkbox\" name=\"auto_approve\" value=\"on\"{checked}> \
         Weitere Amazon-Konten d&uuml;rfen sich verkn&uuml;pfen (sie sehen nichts, bis du sie in Home Assistant zuweist)</label>"
    ));
    inner.push_str("<button type=\"submit\">AWS einrichten</button>");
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
        "<section><h2>3. Bei Amazon anmelden</h2>\
         <p>Der Assistent braucht einmal die Erlaubnis, deinen Skill zu verwalten. Das l&auml;uft ohne Callback in Home Assistant:</p>",
    );
    o.push_str(&form(
        base,
        "/login/url",
        "<button type=\"submit\">Anmelde-Link erzeugen</button>",
    ));
    if let Some(u) = url {
        o.push_str(&format!(
            "<ol><li>Link &ouml;ffnen, bei Amazon anmelden und zustimmen: <a href=\"{0}\" target=\"_blank\" rel=\"noreferrer\">Bei Amazon anmelden</a></li>\
             <li>Der Browser zeigt danach einen Verbindungsfehler f&uuml;r <code>https://localhost/ahb-setup</code>. Das ist gewollt: \
             die komplette Adresse aus der Adresszeile kopieren und hier einf&uuml;gen.</li></ol>",
            esc(u)
        ));
        let mut inner = input(
            "redirect_url",
            "Adresse aus der Adresszeile",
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
        inner.push_str("<button type=\"submit\">Anmelden</button>");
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
        "<section><h2>4. Alexa-Skill anlegen</h2>\
         <p>Legt den Skill an (oder aktualisiert ihn), importiert Manifest und Icons, richtet die Kontoverkn&uuml;pfung ein und \
         hinterlegt die Skill-Zugangsdaten f&uuml;r die Lambda-Funktion.</p>",
    );
    let mut inner = input("skill_name", "Skill-Name", "text", f.name, "required");
    inner.push_str("<label for=\"locale\">Sprache</label><select id=\"locale\" name=\"locale\">");
    for l in LOCALES {
        let sel = if l == f.locale { " selected" } else { "" };
        inner.push_str(&format!("<option{sel}>{}</option>", esc(l)));
    }
    inner.push_str("</select>");
    inner.push_str(&input(
        "countries",
        "L&auml;nder (Kurzcodes, mit Komma getrennt)",
        "text",
        f.countries,
        "required pattern=\"[A-Za-z]{2}(,\\s*[A-Za-z]{2})*\"",
    ));
    inner.push_str(&input(
        "privacy_url",
        "URL der Datenschutzerkl&auml;rung (optional, f&uuml;r Beta-Tests n&ouml;tig)",
        "url",
        f.privacy_url,
        "",
    ));
    inner.push_str(
        "<label for=\"beta\">Beta-Tester (optional, E-Mail-Adressen, eine pro Zeile) &ndash; z.&nbsp;B. f&uuml;r ein zweites Amazon-Konto</label>\
         <textarea id=\"beta\" name=\"beta_testers\" rows=\"3\"></textarea>",
    );
    if !f.key_held {
        inner.push_str(&aws_fields(false));
    }
    inner.push_str("<button type=\"submit\">Skill anlegen / aktualisieren</button>");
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
    o.push_str("<section><h2>5. Fertig</h2>");
    if v.written {
        o.push_str(
            "<p class=\"ok\">Die Konfiguration (<code>config.toml</code>) ist geschrieben. Das Add-on startet die Bridge jetzt von selbst \
             (das kann einige Sekunden dauern; sonst das Add-on neu starten).</p>\
             <p>Danach:</p><ol>\
             <li>In der Alexa-App unter <em>Mehr &rarr; Skills &amp; Spiele &rarr; Meine Skills &rarr; Entwickler</em> den Skill aktivieren und \
             mit dem Amazon-Konto verkn&uuml;pfen.</li>\
             <li>In Home Assistant die Integration <em>AWS Hass Bridge</em> hinzuf&uuml;gen (Einstellungen &rarr; Ger&auml;te &amp; Dienste; \
             falls das Add-on sie neu installiert hat, Home Assistant einmal neu starten).</li>\
             <li>Unter Einstellungen &rarr; Reparaturen erscheint &bdquo;Neues Alexa-Konto&ldquo;: dem Konto einen HA-Benutzer zuweisen. \
             Welche Entit&auml;ten Alexa sieht, stellst du in den Optionen der Integration ein.</li></ol>",
        );
    } else {
        o.push_str(&format!(
            "<p>Schreibt die Konfiguration der Bridge: Thing <code>{}</code>, Endpunkt <code>{}</code>, Zertifikat und Schl&uuml;ssel aus dem \
             Konfigurationsordner, Zugriff auf Home Assistant &uuml;ber den Supervisor. Die Add-on-Optionen <em>deny</em> und <em>cameras</em> \
             werden dabei &uuml;bernommen.</p>",
            esc(v.name),
            esc(v.iot_endpoint)
        ));
        o.push_str(&form(
            base,
            "/finish",
            "<button type=\"submit\">Konfiguration schreiben</button>",
        ));
    }
    o.push_str("</section>");
    o
}

pub fn status(base: &str, mode: Mode, key_held: bool, doctor_only_hint: bool) -> String {
    let mut o = String::from("<section>");
    let mut inner = String::new();
    if mode == Mode::External {
        o.push_str("<p>Pr&uuml;ft Konfiguration, Zertifikat und Home-Assistant-Zugriff der Bridge (<code>doctor</code>).</p>");
    } else {
        o.push_str(
            "<p>Pr&uuml;ft die AWS-Ressourcen (<code>aws-setup status</code>), den Skill (<code>skill status</code>) und, wenn vorhanden, \
             die Bridge-Konfiguration (<code>doctor</code>). Daf&uuml;r wird der AWS-Schl&uuml;ssel gebraucht.</p>",
        );
        inner.push_str(&aws_fields(key_held));
    }
    if doctor_only_hint {
        o.push_str("<p class=\"note\">Noch keine <code>config.toml</code>: doctor wird &uuml;bersprungen.</p>");
    }
    inner.push_str("<button type=\"submit\">Pr&uuml;fen</button>");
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
        "<section><h2>Alles entfernen</h2>\
         <p>Das passiert der Reihe nach:</p><ol>\
         <li>Der Alexa-Skill wird im Entwicklerkonto gel&ouml;scht (falls er angelegt wurde).</li>\
         <li>Alle von diesem Assistenten angelegten AWS-Ressourcen werden gel&ouml;scht (Lambda, Tabelle, IoT-Ding und -Zertifikat, \
         Regeln, Rollen, Update-Benutzer, SSM-Parameter, Log-Gruppen). Ressourcen, die nicht von ihm stammen, bleiben.</li>\
         <li>Erst wenn das gelungen ist, werden Zertifikat, Schl&uuml;ssel, <code>config.toml</code> und die Setup-Dateien im \
         Konfigurationsordner gel&ouml;scht.</li></ol>\
         <p>Die Integration in Home Assistant und die Alexa-Ger&auml;te musst du selbst entfernen. Die Bridge im Add-on l&auml;uft danach mit gel&ouml;schten Zugangsdaten weiter: \
         <strong>Stoppe das Add-on anschlie&szlig;end (oder starte es neu)</strong>.</p>\
         <p class=\"note\">Zur Best&auml;tigung den Namen <strong>{}</strong> eintippen.</p>",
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
    inner.push_str("<button class=\"danger\" type=\"submit\">Alles entfernen</button>");
    o.push_str(&form(base, "/remove", &inner));
    o.push_str("</section>");
    o
}

pub fn job(base: &str, j: &Job) -> (String, Option<u32>) {
    let mut o = format!("<section><small>Vorgang {}</small>", j.id);
    let (txt, refresh) = match j.state {
        JobState::Running => (
            "<p>L&auml;uft &hellip; (die Seite aktualisiert sich selbst)</p>",
            Some(2),
        ),
        JobState::Succeeded => ("<p class=\"ok\">Fertig, ohne Fehler.</p>", None),
        JobState::Failed => (
            "<p class=\"err\">Mit Fehler beendet. Die Schritte lassen sich nach der Korrektur wiederholen.</p>",
            None,
        ),
    };
    o.push_str(txt);
    o.push_str("<pre>");
    o.push_str(&esc(&j.lines.join("\n")));
    o.push_str("</pre>");
    if j.state != JobState::Running {
        o.push_str(&format!(
            "<p><a href=\"{}{}\">Weiter</a></p>",
            esc(base),
            esc(&j.next)
        ));
    }
    o.push_str("</section>");
    (o, refresh)
}
