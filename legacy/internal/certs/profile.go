package certs

import (
	"crypto/sha256"
	"encoding/base64"
	"fmt"
	"html"
	"strings"
)

// Mobileconfig is an Apple configuration profile carrying the root
// certificate: Safari on an iPad offers to install it. After installing,
// full trust is turned on in Settings > General > About > Certificate
// Trust Settings.
func (s *Store) Mobileconfig() []byte {
	der := s.RootDER()
	sum := sha256.Sum256(der)
	id := fmt.Sprintf("%x", sum[:4])
	uuid := func(salt byte) string {
		h := sha256.Sum256(append([]byte{salt}, der...))
		h[6] = h[6]&0x0f | 0x40
		h[8] = h[8]&0x3f | 0x80
		return strings.ToUpper(fmt.Sprintf("%x-%x-%x-%x-%x", h[0:4], h[4:6], h[6:8], h[8:10], h[10:16]))
	}
	b64 := base64.StdEncoding.EncodeToString(der)
	var wrapped strings.Builder
	for len(b64) > 64 {
		wrapped.WriteString(b64[:64] + "\n")
		b64 = b64[64:]
	}
	wrapped.WriteString(b64)
	name := xmlEscape(s.RootName())
	return []byte(`<?xml version="1.0" encoding="UTF-8"?>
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
` + wrapped.String() + `
			</data>
			<key>PayloadDescription</key>
			<string>Lets this device open the module's own pages over HTTPS. It is valid only for the module's network.</string>
			<key>PayloadDisplayName</key>
			<string>` + name + `</string>
			<key>PayloadIdentifier</key>
			<string>local.modemist.root.` + id + `.cert</string>
			<key>PayloadType</key>
			<string>com.apple.security.root</string>
			<key>PayloadUUID</key>
			<string>` + uuid(1) + `</string>
			<key>PayloadVersion</key>
			<integer>1</integer>
		</dict>
	</array>
	<key>PayloadDescription</key>
	<string>The certificate of the Modemist inside your 5G module.</string>
	<key>PayloadDisplayName</key>
	<string>` + name + `</string>
	<key>PayloadIdentifier</key>
	<string>local.modemist.root.` + id + `</string>
	<key>PayloadRemovalDisallowed</key>
	<false/>
	<key>PayloadType</key>
	<string>Configuration</string>
	<key>PayloadUUID</key>
	<string>` + uuid(2) + `</string>
	<key>PayloadVersion</key>
	<integer>1</integer>
</dict>
</plist>
`)
}

func xmlEscape(s string) string { return html.EscapeString(s) }

// guidePage is the install guide; %s are filled in escaped (Guide).
const guidePage = `<!doctype html>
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
`

// Guide is the page that walks through installing the certificate; httpsURL
// is where to go afterwards.
func (s *Store) Guide(httpsURL string) []byte {
	// plain replacement, not html/template: templates keep the Go linker
	// from dropping unused methods, which costs megabytes inside a module
	return []byte(strings.NewReplacer(
		"{{name}}", html.EscapeString(s.RootName()), "{{fingerprint}}", html.EscapeString(s.Fingerprint()),
		"{{https}}", html.EscapeString(httpsURL), "{{net}}", html.EscapeString(network(s.ip).String()),
	).Replace(guidePage))
}
