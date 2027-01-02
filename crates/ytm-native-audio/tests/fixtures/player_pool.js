// Synthetic player script (not YouTube code): names hidden in a string pool.
(function(){
var P="set;alr;yes".split(";"),cfg={signatureTimestamp:20300};
var Ux=function(u,d){this.q={}};
Ux.prototype.set=function(k,v){this.q[k]=v};
Ux.prototype.get=function(k){return this.q[k]};
Ux.prototype.zz=function(){var n=this.q.n;if(n)this.q.n=n.split("").reverse().join("")+"_n"};
var build=function(u,p,s){var o=new Ux(u,!0);o[P[0]](P[1],P[2]);if(s){o.set(p,encodeURIComponent(decodeURIComponent(s).split("").reverse().join("").slice(1)))}return o};
}).call(this);
