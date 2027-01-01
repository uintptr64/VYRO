// Synthetic player script (not YouTube code): namespace object wrapper.
var _yt_player={};
(function(g){var window=this;
var cfg={sts:20200},Ux;
Ux=function(u,d){this.q={}};
Ux.prototype.set=function(k,v){this.q[k]=v};
Ux.prototype.get=function(k){return this.q[k]};
Ux.prototype.zz=function(){var n=this.q.n;if(n)this.q.n=n.split("").reverse().join("")+"_n"};
g.build=function(u,p,s){var o=new Ux(u,true);o.set("alr","yes");if(s){o.set(p,encodeURIComponent(decodeURIComponent(s).split("").reverse().join("").slice(1)))}return o};
})(_yt_player);
