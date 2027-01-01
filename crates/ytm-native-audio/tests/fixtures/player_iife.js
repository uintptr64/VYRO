// Synthetic player script (not YouTube code): one self-called wrapper.
(function(){
var cfg={signatureTimestamp:20100};
var Ux=function(u,d){this.q={}};
Ux.prototype.set=function(k,v){this.q[k]=v};
Ux.prototype.get=function(k){return this.q[k]};
Ux.prototype.zz=function(){var n=this.q.n;if(n)this.q.n=n.split("").reverse().join("")+"_n"};
var build=function(u,p,s){var o=new Ux(u,!0);o.set("alr","yes");if(s){o.set(p,encodeURIComponent(decodeURIComponent(s).split("").reverse().join("").slice(1)))}return o};
}).call(this);
