//! The files for installing the root: an Apple configuration profile and
//! the install guide page. Plain string building, no template engine (as in
//! Go, where html/template cost megabytes inside a module).

use crate::{Store, base64, hex, sha256, wrap64};

impl Store {
    /// An Apple configuration profile carrying the root certificate: Safari
    /// on an iPad offers to install it. After installing, full trust is
    /// turned on in Settings > General > About > Certificate Trust Settings.
    /// The same root always gives the same profile (stable UUIDs).
    pub fn mobileconfig(&self) -> Vec<u8> {
        self.build_mobileconfig(None)
    }

    /// Same as [`Store::mobileconfig`], plus an iOS/iPadOS WebClip payload
    /// (`com.apple.webClip.managed`) that places a full-screen Modemist icon
    /// pointing at `https_url` on the Home Screen when the profile is installed.
    pub fn mobileconfig_with_app(&self, https_url: &str, icon_png: &[u8]) -> Vec<u8> {
        self.build_mobileconfig(Some((https_url, icon_png)))
    }

    fn build_mobileconfig(&self, webclip: Option<(&str, &[u8])>) -> Vec<u8> {
        let der = self.root_der();
        let id = hex(&sha256(der)[..4]);
        let uuid = |salt: u8| {
            let mut h = sha256(&[&[salt][..], der].concat());
            h[6] = h[6] & 0x0f | 0x40;
            h[8] = h[8] & 0x3f | 0x80;
            format!("{}-{}-{}-{}-{}", hex(&h[0..4]), hex(&h[4..6]), hex(&h[6..8]), hex(&h[8..10]), hex(&h[10..16]))
                .to_uppercase()
        };
        let name = escape(self.root_name());
        // The two profiles can both be installed: the one with the icon uses
        // its own identifiers and UUIDs, or iOS may refuse it as a duplicate.
        let (prefix, cert_uuid) = if webclip.is_some() { ("local.modemist.app.", uuid(5)) } else { ("local.modemist.root.", uuid(1)) };
        let cap = 4096 + webclip.map_or(0, |(_, png)| png.len() * 4 / 3 + 1024);
        let mut s = String::with_capacity(cap);
        s.push_str(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>PayloadContent</key>
	<array>
		<dict>
			<key>PayloadCertificateFileName</key>
			<string>modemist-root.cer</string>
			<key>PayloadContent</key>
			<data>
"#,
        );
        s.push_str(&wrap64(&base64(der)));
        s.push_str(
            r#"
			</data>
			<key>PayloadDescription</key>
			<string>"#,
        );
        s.push_str(&match self.domain() {
            None => "Lets this device open the module's own pages over HTTPS. It is valid only for the module's network.".to_string(),
            Some(d) => format!("Lets this device open Modemist on your computer at {} over HTTPS. It is valid only for that domain.", escape(d)),
        });
        s.push_str(
            r#"</string>
			<key>PayloadDisplayName</key>
			<string>"#,
        );
        s.push_str(&name);
        s.push_str(
            r#"</string>
			<key>PayloadIdentifier</key>
			<string>"#,
        );
        s.push_str(prefix);
        s.push_str(&id);
        s.push_str(
            r#".cert</string>
			<key>PayloadType</key>
			<string>com.apple.security.root</string>
			<key>PayloadUUID</key>
			<string>"#,
        );
        s.push_str(&cert_uuid);
        s.push_str(
            r#"</string>
			<key>PayloadVersion</key>
			<integer>1</integer>
		</dict>"#,
        );
        if let Some((https_url, icon_png)) = webclip {
            s.push_str(
                r#"
		<dict>
			<key>FullScreen</key>
			<true/>
			<key>Icon</key>
			<data>
"#,
            );
            s.push_str(&wrap64(&base64(icon_png)));
            s.push_str(
                r#"
			</data>
			<key>IgnoreManifestScope</key>
			<false/>
			<key>IsRemovable</key>
			<true/>
			<key>Label</key>
			<string>Modemist</string>
			<key>PayloadDescription</key>
			<string>Adds a Modemist icon to your Home Screen.</string>
			<key>PayloadDisplayName</key>
			<string>Modemist</string>
			<key>PayloadIdentifier</key>
			<string>"#,
            );
            s.push_str(prefix);
            s.push_str(&id);
            s.push_str(
                r#".webclip</string>
			<key>PayloadType</key>
			<string>com.apple.webClip.managed</string>
			<key>PayloadUUID</key>
			<string>"#,
            );
            s.push_str(&uuid(3));
            s.push_str(
                r#"</string>
			<key>PayloadVersion</key>
			<integer>1</integer>
			<key>Precomposed</key>
			<true/>
			<key>URL</key>
			<string>"#,
            );
            s.push_str(&escape(https_url));
            s.push_str(
                r#"</string>
		</dict>"#,
            );
        }
        let top_uuid = if webclip.is_some() { uuid(4) } else { uuid(2) };
        s.push_str(
            r#"
	</array>
	<key>PayloadDescription</key>
	<string>"#,
        );
        s.push_str(if self.domain().is_some() {
            "The certificate of Modemist on your computer, for remote access."
        } else {
            "The certificate of the Modemist inside your 5G module."
        });
        s.push_str(
            r#"</string>
	<key>PayloadDisplayName</key>
	<string>"#,
        );
        s.push_str(&name);
        if webclip.is_some() {
            s.push_str(" + Home Screen icon");
        }
        s.push_str(
            r#"</string>
	<key>PayloadIdentifier</key>
	<string>"#,
        );
        s.push_str(prefix);
        s.push_str(&id);
        s.push_str(
            r#"</string>
	<key>PayloadRemovalDisallowed</key>
	<false/>
	<key>PayloadType</key>
	<string>Configuration</string>
	<key>PayloadUUID</key>
	<string>"#,
        );
        s.push_str(&top_uuid);
        s.push_str(
            r#"</string>
	<key>PayloadVersion</key>
	<integer>1</integer>
</dict>
</plist>
"#,
        );
        s.into_bytes()
    }

    /// The page that walks through installing the certificate (served at
    /// `/cert`); `https_url` is where to go afterwards.
    pub fn guide(&self, https_url: &str) -> String {
        replace(
            GUIDE_PAGE,
            &[
                ("{{title}}", if self.domain().is_some() { "安装远程访问证书" } else { "安装模块证书" }),
                (
                    "{{intro}}",
                    &if self.domain().is_some() {
                        format!(
                            "从外网打开电脑上的 Modemist 要用 HTTPS。这张证书由电脑上的 Modemist 自己生成，只对 {} 这个域名有效，每台设备装一次。装好以后打开 Modemist，粘贴电脑上 Modemist「设置 → 远程访问」里的 API key 才能用。",
                            escape(&self.network())
                        )
                    } else {
                        format!(
                            "iPad / iPhone 上打电话要用麦克风，安装成桌面应用也需要 HTTPS。这张证书由模块自己生成，只对模块所在的网段（{}）有效，每个盒子装一次。",
                            escape(&self.network())
                        )
                    },
                ),
                ("{{name}}", &escape(self.root_name())),
                ("{{fingerprint}}", &escape(&self.fingerprint())),
                ("{{https}}", &escape(https_url)),
            ],
        )
    }
}

/// The install guide; the `{{…}}` are filled in escaped (Store::guide).
const GUIDE_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{{title}} · Modemist</title>
<link rel="icon" href="/icons/icon-192.png">
<link rel="apple-touch-icon" sizes="180x180" href="/icons/apple-touch-icon.png">
<style>body{font:16px/1.6 -apple-system,system-ui,sans-serif;max-width:640px;margin:32px auto;padding:0 16px;color:#17191c}
.head{display:flex;align-items:center;gap:14px;margin-bottom:12px}
.head img{width:48px;height:48px;border-radius:11px;flex:none;box-shadow:0 2px 6px rgba(0,0,0,.12)}
.head h1{margin:0;font-size:24px;line-height:1.3}
a.btn{display:inline-block;padding:9px 16px;border:1px solid #7e8287;border-radius:8px;text-decoration:none;color:#17191c;margin:4px 8px 4px 0}
a.btn.primary{background:#a23a00;border-color:#a23a00;color:#fff;font-weight:600}
code{font:14px ui-monospace,monospace;word-break:break-all}li{margin:10px 0}.sub{font-size:14px;color:#5a4137;margin-top:4px}</style></head>
<body>
<div class="head"><img src="/icons/apple-touch-icon.png" alt="Modemist"><h1>{{title}}</h1></div>
<p>{{intro}}</p>
<ol>
<li>
  <a class="btn primary" href="/cert/modemist-app.mobileconfig">下载描述文件（证书 + 桌面图标）</a>
  <div class="sub">iPad / iPhone 推荐：安装后主屏幕会直接出现 Modemist 图标。<br>Mac 或想自己在 Safari 添加图标，请用 <a href="/cert/modemist.mobileconfig">仅证书描述文件</a>；Android / 其他设备请用 <a href="/cert/modemist-root.cer">证书文件 (.cer)</a>。</div>
</li>
<li>打开“设置 → 通用 → VPN 与设备管理”，点刚下载的描述文件并安装。</li>
<li>打开“设置 → 通用 → 关于本机 → 证书信任设置”，把“{{name}}”的完全信任打开。这一步不做，Safari 仍然不认它。</li>
<li>点主屏幕上的 Modemist 图标打开，或者在 Safari 打开 <a href="{{https}}">{{https}}</a> 后点分享 →“添加到主屏幕”。</li>
</ol>
<p>核对证书指纹（SHA-256）：<br><code>{{fingerprint}}</code></p>
</body></html>
"#;

/// Replaces each key with its value in one pass (like Go's
/// strings.NewReplacer: a value is never searched again).
fn replace(text: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len() + 256);
    let mut rest = text;
    'scan: while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        for (k, v) in pairs {
            if let Some(after) = rest.strip_prefix(k) {
                out.push_str(v);
                rest = after;
                continue 'scan;
            }
        }
        out.push_str("{{");
        rest = &rest[2..];
    }
    out.push_str(rest);
    out
}

/// Escapes for HTML and XML text (as Go's html.EscapeString).
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_once() {
        let pairs = [("{{a}}", "{{b}}"), ("{{b}}", "B")];
        assert_eq!(replace("x{{a}}y{{b}}z{{c}}{{", &pairs), "x{{b}}yBz{{c}}{{");
        assert_eq!(escape(r#"<a href="x">'&'</a>"#), "&lt;a href=&#34;x&#34;&gt;&#39;&amp;&#39;&lt;/a&gt;");
    }
}
