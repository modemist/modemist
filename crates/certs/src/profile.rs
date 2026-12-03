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
        let mut s = String::with_capacity(4096);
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
			<string>Lets this device open the module's own pages over HTTPS. It is valid only for the module's network.</string>
			<key>PayloadDisplayName</key>
			<string>"#,
        );
        s.push_str(&name);
        s.push_str(
            r#"</string>
			<key>PayloadIdentifier</key>
			<string>local.modemist.root."#,
        );
        s.push_str(&id);
        s.push_str(
            r#".cert</string>
			<key>PayloadType</key>
			<string>com.apple.security.root</string>
			<key>PayloadUUID</key>
			<string>"#,
        );
        s.push_str(&uuid(1));
        s.push_str(
            r#"</string>
			<key>PayloadVersion</key>
			<integer>1</integer>
		</dict>
	</array>
	<key>PayloadDescription</key>
	<string>The certificate of the Modemist inside your 5G module.</string>
	<key>PayloadDisplayName</key>
	<string>"#,
        );
        s.push_str(&name);
        s.push_str(
            r#"</string>
	<key>PayloadIdentifier</key>
	<string>local.modemist.root."#,
        );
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
        s.push_str(&uuid(2));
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
                ("{{name}}", &escape(self.root_name())),
                ("{{fingerprint}}", &escape(&self.fingerprint())),
                ("{{https}}", &escape(https_url)),
                ("{{net}}", &escape(&self.network())),
            ],
        )
    }
}

/// The install guide; the `{{…}}` are filled in escaped (Store::guide).
const GUIDE_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>安装模块证书</title>
<style>body{font:16px/1.6 -apple-system,system-ui,sans-serif;max-width:640px;margin:32px auto;padding:0 16px;color:#17191c}
a.btn{display:inline-block;padding:8px 16px;border:1px solid #7e8287;border-radius:6px;text-decoration:none;color:#17191c}
code{font:14px ui-monospace,monospace;word-break:break-all}li{margin:8px 0}</style></head>
<body>
<h1>安装模块证书</h1>
<p>iPad 上打电话要用麦克风，Safari 只在 HTTPS 页面里给麦克风。这张证书是模块自己生成的，只对模块所在的网段（{{net}}）有效，每个盒子装一次。</p>
<ol>
<li><a class="btn" href="/cert/modemist.mobileconfig">下载描述文件</a>（iPad、iPhone、Mac），或者 <a href="/cert/modemist-root.cer">下载证书文件</a>（其它设备）。</li>
<li>打开"设置 → 通用 → VPN 与设备管理"，点刚下载的描述文件，安装。</li>
<li>打开"设置 → 通用 → 关于本机 → 证书信任设置"，把"{{name}}"的完全信任打开。这一步不做，Safari 仍然不认它。</li>
<li>打开 <a href="{{https}}">{{https}}</a>。</li>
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
